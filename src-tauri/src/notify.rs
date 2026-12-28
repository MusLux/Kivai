//! 全部轮次跑完时的完成提醒。
//!
//! 只在**整个 Kivai 都不在前台**时发：主窗口、工具窗口、扩展窗口任意一个有焦点
//! 就算在前台。并行会话、排队中的轮次、子 Agent 背景续聊都计入 `PENDING`，
//! 等最后一条落下才发一条——不是每个会话各发一条。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::state::AppState;

/// 还没结束的轮次（含排队和后台续聊）。
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// 这一批里成功完成的轮数，以及最近一条成功轮次的会话标题。
///
/// 失败/取消/空输出不写这里；混合成功与失败时只按成功轮数说「N 轮已完成」。
static SUCCESS: Mutex<Option<(String, usize)>> = Mutex::new(None);

/// 一轮从进入命令到收尾的 RAII 计数。
///
/// `new` 时 +1（排队中也算），`Drop` 时 -1；减到 0 且这一批里有成功轮次时，
/// 发一条 Windows 通知并清空记录。
pub struct CompletionGuard {
    app: AppHandle,
}

impl CompletionGuard {
    pub fn new(app: AppHandle) -> Self {
        PENDING.fetch_add(1, Ordering::SeqCst);
        Self { app }
    }

    /// 这一轮真的成功、用户点开能看到新内容时调用（后台续聊不算）。
    pub fn mark_success(&self, session_id: &str) {
        let title = self
            .app
            .try_state::<AppState>()
            .and_then(|state| {
                state
                    .with_db(|conn| crate::db::get_session(conn, session_id))
                    .ok()
                    .flatten()
            })
            .map(|s| s.title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "会话".to_string());
        let title = clip(&title, 60);
        if let Ok(mut slot) = SUCCESS.lock() {
            match slot.as_mut() {
                Some((last, count)) => {
                    *last = title;
                    *count += 1;
                }
                None => *slot = Some((title, 1)),
            }
        }
    }

    fn notify(&self, title: String, count: usize) {
        // 只要 Kivai 的任意窗口（主窗口、工具/扩展窗口）有焦点，就算在前台。
        // 不能只看 main：用户正在用工具窗口时，main 本来就没有焦点。
        let foreground = self
            .app
            .windows()
            .values()
            .any(|w| w.is_focused().unwrap_or(false));
        if foreground {
            return;
        }
        let body = if count <= 1 {
            format!("「{title}」这一轮已经完成。")
        } else {
            format!("{count} 轮已经完成，点开查看结果。")
        };
        if let Err(e) = self
            .app
            .notification()
            .builder()
            .title("Kivai（开元）")
            .body(body)
            .show()
        {
            // 通知发不出去不影响这一轮；开发版/裸 exe 没有 AUMID 时属正常。
            eprintln!("[通知] 完成提醒发送失败：{e}");
        }
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        // 只有把计数减到 0 的那一条负责收尾：并行的其他轮次还没结束。
        if PENDING.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let success = SUCCESS.lock().ok().and_then(|mut slot| slot.take());
        if let Some((title, count)) = success {
            self.notify(title, count);
        }
    }
}

/// 会话标题裁到 `max` 个字符：Windows 通知会硬截，带上半个词很难看。
fn clip(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
