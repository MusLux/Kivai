//! 操作幂等登记。
//!
//! ## 它解决的是「同一次意图被投递两次」，不是「同样的参数做了两次」
//!
//! 这两件事必须分开，否则机制一定会做错：
//!
//! - **同一次意图的重复投递**（双击、IPC 重发、前端重试）：只执行一次；
//!   已完成就返回上次的结果引用，进行中就返回「进行中」。
//! - **新意图**（哪怕参数一模一样）：必须重新执行。用户对生成结果不满意再点
//!   一次，是一个新意图，必须产生新文件；再点一次「新建会话」也是一个新意图，
//!   必须按当前的目录绑定再建一个。
//!
//! 所以这里的键**只认调用方给的 `op_id`**，绝不按内容或参数去重。参数指纹
//! （`fingerprint`）只用来发现「同一个 op_id 带了不同参数」这种调用方 bug：
//! 发现就返回 [`Begin::Conflict`]，不猜、不覆盖。
//!
//! ## 调用方的契约
//!
//! `op_id` 必须在**用户动作开始的地方**生成（按钮的 click handler），只在这个
//! 动作的生命周期内复用；重试复用同一个，新动作必须新生成。**不能放在 IPC
//! 封装里自动生成**——那样一次双击会生成两个 id，后端就会老老实实执行两次，
//! 这一层等于没做。
//!
//! ## 状态机
//!
//! ```text
//! 无记录 ──begin──> running ──finish_done──> done
//!                      │                     （重复 begin 返回 Done）
//!                      ├──finish_failed──> failed（重复 begin 允许重来）
//!                      ├──finish_unknown─> unknown（重复 begin 拒绝）
//!                      └──超时/进程重启──> unknown
//! ```
//!
//! `failed` 只用于**确定没有产生副作用**的失败；超时、被取消、进程中途退出
//! 一律走 `unknown`，因为那些情况下副作用可能已经发生，自动重试是危险的。

use crate::error::Result;
use rusqlite::{params, Connection, OptionalExtension};

/// `running` 超过这么久还停着，就当成「结果未知」。
///
/// 用户触发的操作没有一个是分钟级以上的；进程重启会把所有 `running` 直接扫成
/// `unknown`，这个超时只是兜住同一进程里卡死的任务。
pub const RUNNING_STALE_MS: i64 = 30 * 60 * 1000;

/// 多久之后清掉旧记录。只影响审计和重放窗口，不影响正确性。
pub const KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// 一次 `begin` 的结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Begin {
    /// 没有记录，已置为 `running`：调用方现在真的去执行。
    New,
    /// 同一次操作还在跑。调用方应当告诉界面「进行中」，不要并行再起一份。
    Running,
    /// 已经完成过：里面是上次存的结果引用（由各操作自己解释，比如会话 id）。
    Done(String),
    /// 上次的结果不确定（超时/崩溃/进程重启）：禁止自动重试。
    Unknown,
    /// 同一个 `op_id` 被拿来做了另一件事（kind 或参数不同）。调用方有 bug。
    Conflict,
}

/// 开始一次操作。
///
/// 必须先于任何副作用调用；拿到 [`Begin::New`] 才允许往下执行。
pub fn begin(conn: &Connection, op_id: &str, kind: &str, fingerprint: &str) -> Result<Begin> {
    let now = crate::db::now_ms();
    let existing: Option<(String, String, String, Option<String>, i64)> = conn
        .query_row(
            "SELECT kind, fingerprint, status, result, updated_at
               FROM operations WHERE op_id = ?1",
            params![op_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )
        .optional()?;

    let Some((old_kind, old_fp, status, result, updated_at)) = existing else {
        conn.execute(
            "INSERT INTO operations
                 (op_id, kind, fingerprint, status, result, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'running', NULL, ?4, ?4)",
            params![op_id, kind, fingerprint, now],
        )?;
        return Ok(Begin::New);
    };

    // 同一个 op_id 干了另一件事：这是调用方的错，不能当成重放。
    if old_kind != kind || old_fp != fingerprint {
        return Ok(Begin::Conflict);
    }

    match status.as_str() {
        "done" => Ok(Begin::Done(result.unwrap_or_default())),
        "unknown" => Ok(Begin::Unknown),
        "failed" => {
            // 确定没有副作用，允许同一个 op_id 重来。
            conn.execute(
                "UPDATE operations SET status = 'running', result = NULL, updated_at = ?2
                  WHERE op_id = ?1",
                params![op_id, now],
            )?;
            Ok(Begin::New)
        }
        _ => {
            // running：同一进程里没卡太久就是真的还在跑；卡太久按未知处理。
            if now.saturating_sub(updated_at) > RUNNING_STALE_MS {
                conn.execute(
                    "UPDATE operations SET status = 'unknown', updated_at = ?2 WHERE op_id = ?1",
                    params![op_id, now],
                )?;
                Ok(Begin::Unknown)
            } else {
                Ok(Begin::Running)
            }
        }
    }
}

/// 操作成功：记下结果引用，之后同一个 `op_id` 会重放它。
pub fn finish_done(conn: &Connection, op_id: &str, result: &str) -> Result<()> {
    conn.execute(
        "UPDATE operations SET status = 'done', result = ?2, updated_at = ?3
          WHERE op_id = ?1",
        params![op_id, result, crate::db::now_ms()],
    )?;
    Ok(())
}

/// 操作确定没有产生副作用（参数校验失败、请求被拒、查库失败等）。
pub fn finish_failed(conn: &Connection, op_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE operations SET status = 'failed', result = NULL, updated_at = ?2
          WHERE op_id = ?1",
        params![op_id, crate::db::now_ms()],
    )?;
    Ok(())
}

/// 操作结果不确定（超时、被取消、进程中途退出）：之后禁止自动重试。
///
/// 目前所有调用点都能确定失败前没有副作用（走 [`finish_failed`]）；进程重启
/// 和同一进程里卡死的情况由 [`sweep_running`] 与 [`begin`] 的过期判断兜底。
/// 这里保留状态机的这个出口，不删。
#[allow(dead_code)]
pub fn finish_unknown(conn: &Connection, op_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE operations SET status = 'unknown', updated_at = ?2 WHERE op_id = ?1",
        params![op_id, crate::db::now_ms()],
    )?;
    Ok(())
}

/// 启动时调用：上一个进程留下的 `running` 全部按「结果未知」处理。
///
/// 进程都重启了，那些任务不可能还在跑；它们当时有没有产生副作用，只有天知道。
pub fn sweep_running(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE operations SET status = 'unknown', updated_at = ?1 WHERE status = 'running'",
        params![crate::db::now_ms()],
    )?;
    Ok(())
}

/// 清掉过期的历史记录。在启动时顺带跑一次就够。
pub fn sweep_old(conn: &Connection) -> Result<()> {
    let cutoff = crate::db::now_ms().saturating_sub(KEEP_MS);
    conn.execute(
        "DELETE FROM operations WHERE updated_at < ?1 AND status != 'running'",
        params![cutoff],
    )?;
    Ok(())
}

/// 把前端传来的 `op_id` 收口：空串是坏输入，不能当成一个合法键。
pub fn require_op_id(op_id: &str) -> Result<String> {
    let id = op_id.trim().to_string();
    if id.is_empty() {
        return Err(crate::error::KivaiError::Msg(
            "这次操作没有带操作 id，已拒绝执行。刷新界面后再试。".into(),
        ));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn
    }

    #[test]
    fn first_begin_is_new_second_is_running_then_done_replays() {
        let conn = db();
        assert_eq!(begin(&conn, "op1", "create_session", "ungrouped").unwrap(), Begin::New);
        assert_eq!(begin(&conn, "op1", "create_session", "ungrouped").unwrap(), Begin::Running);
        finish_done(&conn, "op1", "session-1").unwrap();
        assert_eq!(
            begin(&conn, "op1", "create_session", "ungrouped").unwrap(),
            Begin::Done("session-1".into())
        );
    }

    #[test]
    fn same_id_with_different_params_is_a_conflict() {
        let conn = db();
        assert_eq!(begin(&conn, "op1", "create_session", "ungrouped").unwrap(), Begin::New);
        assert_eq!(
            begin(&conn, "op1", "create_session", "project:p1").unwrap(),
            Begin::Conflict
        );
        assert_eq!(begin(&conn, "op1", "compress", "ungrouped").unwrap(), Begin::Conflict);
    }

    #[test]
    fn failed_can_retry_unknown_cannot() {
        let conn = db();
        begin(&conn, "a", "compress", "s1").unwrap();
        finish_failed(&conn, "a").unwrap();
        assert_eq!(begin(&conn, "a", "compress", "s1").unwrap(), Begin::New);

        begin(&conn, "b", "compress", "s1").unwrap();
        finish_unknown(&conn, "b").unwrap();
        assert_eq!(begin(&conn, "b", "compress", "s1").unwrap(), Begin::Unknown);
    }

    #[test]
    fn startup_sweep_turns_running_into_unknown() {
        let conn = db();
        begin(&conn, "op1", "compress", "s1").unwrap();
        sweep_running(&conn).unwrap();
        assert_eq!(begin(&conn, "op1", "compress", "s1").unwrap(), Begin::Unknown);
    }

    #[test]
    fn empty_op_id_is_refused() {
        assert!(require_op_id("  ").is_err());
        assert_eq!(require_op_id(" x ").unwrap(), "x");
    }
}
