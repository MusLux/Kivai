//! Relay 的任务库（`relay.db`）。
//!
//! ## 为什么和 `kivai.db` 分开
//!
//! 中转任务是**跨进程**的：Kivai 关掉再打开、WorkBuddy 中途重启，任务和结果
//! 都得在。把它塞进 `kivai.db` 会让「用户删会话」这类操作的备份/迁移边界变复杂；
//! 分开之后，中转库坏了只影响中转，会话和记忆照常。两者靠 `parent_session_id`
//! 关联，没有外键——会话被删时中转结果自然没人收，交给投递层按「会话不见了」
//! 丢弃即可。
//!
//! ## 领取是原子的
//!
//! 只靠「先 SELECT 再 UPDATE」会有一个窗口：两个 Worker 同时看到同一条 queued。
//! 所以领取走 `UPDATE ... WHERE id = (SELECT ... LIMIT 1) AND status = 'queued'`
//! 再用 `RETURNING` 取回；改到 0 行就是没抢到，重试一次即可。后续的提交全部
//! 认 `claim_token`，旧 Worker 拿着过期令牌交卷会被拒。
//!
//! ## 租约到期不等于失败
//!
//! Worker 可能只是关了窗口。`working` 的任务租约过期后回到 `queued`，让下一个
//! 轮询的人接手；`input_required` 不回收——它等的是 Kivai 的回答，不是 Worker。
//!
//! ## 清理只碰终态
//!
//! 中转库是运行态数据，不是用户的对话记录：终态任务结束满 7 天、且已投递或已
//! 作废之后，正文清空只留墓碑（id、状态、时间、领取信息）。保留领取信息是为了
//! 让对端迟到的重复交卷仍然得到「任务已经结束」，而不是「找不到这个任务」。
//! `queued`/`working`/`input_required` 一律不清理；投进 `kivai.db` 会话里的
//! 消息副本也不清理。进度心跳不落库长期保留——最新进度在 `tasks.progress` 里，
//! 事件流水只留状态迁移。

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

/// 任务状态。字符串落库，和 MCP 返回保持同一套词。
pub const STATUS_QUEUED: &str = "queued";
pub const STATUS_WORKING: &str = "working";
pub const STATUS_INPUT_REQUIRED: &str = "input_required";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_CANCELED: &str = "canceled";

/// 一次领取默认给多久。ETA 比这更长时按 ETA 再加一截，见 [`lease_for`]。
const DEFAULT_LEASE: Duration = Duration::from_secs(30 * 60);
const LEASE_GRACE: Duration = Duration::from_secs(15 * 60);
const MAX_LEASE: Duration = Duration::from_secs(24 * 60 * 60);

/// 终态任务保留多久再变墓碑。
pub const CLEANUP_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// 清理最快多久跑一次（宿主 tick 里判断，时间记在 `meta` 表）。
const CLEANUP_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
/// 一次最多墓碑多少条，避免一次持锁太久；剩下的下次接着清。
const CLEANUP_BATCH: i64 = 1000;
/// 两阶段投递的认领时限：认领后进程挂了，超过这个时间才允许另一个 tick 重投。
/// 正常路径在 append 成功后立刻标记完成，所以这个值只需要覆盖一次落库的耗时。
const DELIVERY_CLAIM_TTL_MS: i64 = 5 * 60 * 1000;

/// Worker 一次交回的正文上限（字符）。超了**直接拒绝**，不做静默截断——
/// 截一半再回灌，看起来像交了、其实关键内容已经没了。让对端自己把正文写成
/// 文件、交路径和摘要，或者拆成更短的进度。
pub const MAX_RESULT_CHARS: usize = 512 * 1024;
pub const MAX_QUESTION_CHARS: usize = 32 * 1024;
pub const MAX_PROGRESS_CHARS: usize = 4 * 1024;

/// 打开（必要时建表）中转库。
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let conn = Connection::open(path)?;
    init(&conn)?;
    Ok(conn)
}

/// 文件库打不开时的兜底：内存库，进程退出即丢。
///
/// 只在「文件确实坏了、改名备份也失败」时用，保证中转库的问题不会拖垮应用启动。
pub fn open_in_memory() -> rusqlite::Result<Connection> {
    let conn = Connection::open_in_memory()?;
    init(&conn)?;
    Ok(conn)
}

fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;

         CREATE TABLE IF NOT EXISTS tasks (
             id                  TEXT PRIMARY KEY,
             title               TEXT NOT NULL,
             instructions        TEXT NOT NULL,
             payload             TEXT,
             peer                TEXT,
             status              TEXT NOT NULL,
             priority            INTEGER NOT NULL DEFAULT 0,
             eta_at              INTEGER,
             created_at          INTEGER NOT NULL,
             updated_at          INTEGER NOT NULL,
             claimed_by          TEXT,
             claim_token         TEXT,
             lease_until         INTEGER,
             heartbeat_at        INTEGER,
             attempts            INTEGER NOT NULL DEFAULT 0,
             max_attempts        INTEGER NOT NULL DEFAULT 3,
             progress            TEXT,
             question            TEXT,
             answer              TEXT,
             result              TEXT,
             error               TEXT,
             parent_session_id   TEXT,
             web_enabled         INTEGER NOT NULL DEFAULT 0,
             delivered_at        INTEGER,
             delivering_at       INTEGER,
             input_delivered_at  INTEGER,
             input_delivering_at INTEGER,
             ignored_at          INTEGER,
             completed_at        INTEGER,
             version             INTEGER NOT NULL DEFAULT 0,
             tombstoned_at       INTEGER,
             board_hidden_at     INTEGER
         );
         CREATE INDEX IF NOT EXISTS tasks_status_peer
             ON tasks(status, peer, priority DESC, created_at ASC);
         CREATE INDEX IF NOT EXISTS tasks_parent
             ON tasks(parent_session_id, created_at DESC);

         CREATE TABLE IF NOT EXISTS task_events (
             id          INTEGER PRIMARY KEY AUTOINCREMENT,
             task_id     TEXT NOT NULL,
             kind        TEXT NOT NULL,
             message     TEXT,
             data        TEXT,
             created_at  INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS task_events_task
             ON task_events(task_id, created_at DESC);
         CREATE INDEX IF NOT EXISTS task_events_kind
             ON task_events(kind);

         CREATE TABLE IF NOT EXISTS task_artifacts (
             id          INTEGER PRIMARY KEY AUTOINCREMENT,
             task_id     TEXT NOT NULL,
             name        TEXT NOT NULL,
             mime        TEXT,
             path        TEXT,
             size        INTEGER,
             created_at  INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS task_artifacts_task
             ON task_artifacts(task_id, created_at ASC);

         CREATE TABLE IF NOT EXISTS worker_seen (
             worker        TEXT PRIMARY KEY,
             last_seen_at  INTEGER NOT NULL
         );

         CREATE TABLE IF NOT EXISTS meta (
             key    TEXT PRIMARY KEY,
             value  TEXT NOT NULL
         );",
    )?;
    // 老库补列。新库建表时已经带着，这里不会命中。
    add_column_if_missing(conn, "tombstoned_at", "INTEGER")?;
    add_column_if_missing(conn, "answer", "TEXT")?;
    add_column_if_missing(conn, "delivering_at", "INTEGER")?;
    add_column_if_missing(conn, "input_delivering_at", "INTEGER")?;
    add_column_if_missing(conn, "board_hidden_at", "INTEGER")?;
    Ok(())
}

/// 老库迁移用：缺哪列补哪列。列名和类型都是代码里的常量，不接用户输入。
fn add_column_if_missing(
    conn: &Connection,
    name: &str,
    ty: &str,
) -> rusqlite::Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pragma_table_info('tasks') WHERE name = ?1
         )",
        params![name],
        |r| r.get(0),
    )?;
    if !exists {
        conn.execute(&format!("ALTER TABLE tasks ADD COLUMN {name} {ty}"), [])?;
    }
    Ok(())
}

/// 一条任务的只读视图。字段名用 camelCase，前端和 MCP 共用同一份形状。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub title: String,
    pub instructions: String,
    pub payload: Option<serde_json::Value>,
    pub peer: Option<String>,
    pub status: String,
    pub priority: i64,
    pub eta_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub claimed_by: Option<String>,
    pub attempts: i64,
    pub max_attempts: i64,
    pub progress: Option<String>,
    pub question: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub parent_session_id: Option<String>,
    pub completed_at: Option<i64>,
    pub version: i64,
}

impl Task {
    /// 短 id，给模型和界面看。完整 id 仍然在 `id` 里。
    pub fn short_id(&self) -> &str {
        let end = self.id.len().min(8);
        &self.id[..end]
    }

    pub fn is_finished(&self) -> bool {
        matches!(
            self.status.as_str(),
            STATUS_COMPLETED | STATUS_FAILED | STATUS_CANCELED
        )
    }
}

/// 对端交回的产物。只记名字、类型、大小和**路径**：Kivai 不读文件内容，
/// 也不把文件拷进项目目录——路径是对端自己的，这里只当一段不可信文本展示。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub name: String,
    pub mime: Option<String>,
    pub path: Option<String>,
    pub size: Option<i64>,
}

/// 新任务的入参。
pub struct NewTask {
    pub title: String,
    pub instructions: String,
    pub payload: Option<serde_json::Value>,
    pub peer: Option<String>,
    pub priority: i64,
    pub eta_at: Option<i64>,
    pub max_attempts: i64,
    pub parent_session_id: Option<String>,
    pub web_enabled: bool,
}

/// 建一条任务，返回它。
pub fn create(conn: &Connection, new: NewTask) -> rusqlite::Result<Task> {
    let now = crate::db::now_ms();
    let id = format!("tsk_{}", uuid::Uuid::new_v4().simple());
    let payload = new
        .payload
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .ok()
        .flatten();
    conn.execute(
        "INSERT INTO tasks
           (id, title, instructions, payload, peer, status, priority, eta_at,
            created_at, updated_at, max_attempts, parent_session_id, web_enabled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?11, ?12)",
        params![
            id,
            new.title,
            new.instructions,
            payload,
            new.peer,
            STATUS_QUEUED,
            new.priority,
            new.eta_at,
            now,
            new.max_attempts.clamp(1, 10),
            new.parent_session_id,
            if new.web_enabled { 1 } else { 0 },
        ],
    )?;
    event(conn, &id, "created", Some("任务已加入队列"), None)?;
    get(conn, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// 按 id 取一条。
pub fn get(conn: &Connection, id: &str) -> rusqlite::Result<Option<Task>> {
    conn.query_row(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version
           FROM tasks WHERE id = ?1",
        params![id],
        task_from_row,
    )
    .optional()
}

/// 某条会话派出去的任务，新的在前。
pub fn for_session(conn: &Connection, session_id: &str) -> rusqlite::Result<Vec<Task>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version
           FROM tasks
          WHERE parent_session_id = ?1
            AND ignored_at IS NULL
            AND tombstoned_at IS NULL
          ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map(params![session_id], task_from_row)?;
    rows.collect()
}

/// 所有没被忽略的任务。模型的中转工具也读这一份，所以用户的看板清理不能写
/// 进这里的判据。
pub fn all_visible(conn: &Connection) -> rusqlite::Result<Vec<Task>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version
           FROM tasks
          WHERE ignored_at IS NULL
            AND tombstoned_at IS NULL
          ORDER BY
            CASE status
              WHEN 'input_required' THEN 0
              WHEN 'working' THEN 1
              WHEN 'queued' THEN 2
              ELSE 3
            END,
            created_at DESC",
    )?;
    let rows = stmt.query_map([], task_from_row)?;
    rows.collect()
}

/// 任务看板用的清单：在 [`all_visible`] 的基础上再滤掉用户从看板清掉的条目。
///
/// 单独一条查询、不把 `board_hidden_at` 塞进 `all_visible`：模型的中转工具也读
/// 那一份，用户清理看板只该影响看板，不能顺手让模型看不见这条任务。
pub fn board_visible(conn: &Connection) -> rusqlite::Result<Vec<Task>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version
           FROM tasks
          WHERE ignored_at IS NULL
            AND tombstoned_at IS NULL
            AND board_hidden_at IS NULL
          ORDER BY
            CASE status
              WHEN 'input_required' THEN 0
              WHEN 'working' THEN 1
              WHEN 'queued' THEN 2
              ELSE 3
            END,
            created_at DESC",
    )?;
    let rows = stmt.query_map([], task_from_row)?;
    rows.collect()
}

/// 用户从看板清掉一条已结束的外部任务。只写隐藏标记：任务记录、结果、产物、
/// 投递和模型那边的中转工具清单都不变。进行中的任务不接这个操作。
pub fn hide_from_board(conn: &Connection, task_id: &str) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE tasks
            SET board_hidden_at = ?1
          WHERE id = ?2
            AND board_hidden_at IS NULL
            AND status IN ('completed', 'failed', 'canceled')",
        params![crate::db::now_ms(), task_id],
    )?;
    Ok(changed > 0)
}

/// 把所有已结束的外部任务从看板清掉，返回清了几条。
pub fn hide_finished_from_board(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE tasks
            SET board_hidden_at = ?1
          WHERE board_hidden_at IS NULL
            AND status IN ('completed', 'failed', 'canceled')",
        params![crate::db::now_ms()],
    )
}

/// 一条任务交回的产物，按交卷顺序。
pub fn artifacts_of(conn: &Connection, task_id: &str) -> rusqlite::Result<Vec<Artifact>> {
    let mut stmt = conn.prepare(
        "SELECT name, mime, path, size
           FROM task_artifacts
          WHERE task_id = ?1
          ORDER BY created_at ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![task_id], |r| {
        Ok(Artifact {
            name: r.get(0)?,
            mime: r.get(1)?,
            path: r.get(2)?,
            size: r.get(3)?,
        })
    })?;
    rows.collect()
}

/// 每条可视任务有几个产物，给任务看板显示「产物 N 个」。
pub fn artifact_counts(
    conn: &Connection,
) -> rusqlite::Result<std::collections::HashMap<String, i64>> {
    let mut stmt = conn.prepare(
        "SELECT a.task_id, COUNT(*)
           FROM task_artifacts a
           JOIN tasks t ON t.id = a.task_id
          WHERE t.ignored_at IS NULL AND t.tombstoned_at IS NULL
          GROUP BY a.task_id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    rows.collect()
}

/// 记一笔「这个 Worker 刚来问过活」。只用于看板上的最近在线，不参与调度。
pub fn touch_worker(conn: &Connection, worker: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO worker_seen (worker, last_seen_at) VALUES (?1, ?2)
         ON CONFLICT(worker) DO UPDATE SET last_seen_at = excluded.last_seen_at",
        params![worker, crate::db::now_ms()],
    )?;
    Ok(())
}

/// 所有 Worker 最后一次来问活的时间。
pub fn worker_last_seen(
    conn: &Connection,
) -> rusqlite::Result<std::collections::HashMap<String, i64>> {
    let mut stmt = conn.prepare("SELECT worker, last_seen_at FROM worker_seen")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    rows.collect()
}

/// Worker 手上还没交卷的任务，连同领取令牌一起给——`relay_work_next` 每次
/// 都要把令牌带上，Worker 才不会因为「上次的响应丢了」而交不了卷。
pub fn active_claim(
    conn: &Connection,
    worker: &str,
) -> rusqlite::Result<Option<(Task, String)>> {
    conn.query_row(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version, claim_token
           FROM tasks
          WHERE claimed_by = ?1
            AND status IN ('working', 'input_required')
            AND ignored_at IS NULL
            AND tombstoned_at IS NULL
          ORDER BY updated_at DESC LIMIT 1",
        params![worker],
        |r| Ok((task_from_row(r)?, r.get::<_, Option<String>>(20)?.unwrap_or_default())),
    )
    .optional()
}

/// 有没有一次「到点催问」还没被 Worker 的进度更新消化掉。
///
/// 判断用的是时间先后：催问事件晚于任务最后一次更新，就说明 Worker 还没回过话。
pub fn open_query(conn: &Connection, task: &Task) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT message FROM task_events
          WHERE task_id = ?1 AND kind = 'query' AND created_at > ?2
          ORDER BY created_at DESC LIMIT 1",
        params![task.id, task.updated_at],
        |r| r.get::<_, Option<String>>(0),
    )
    .optional()
    .map(|v| v.flatten())
}

/// 领一条 queued。`peer` 为空表示任何 Worker 都能接。
///
/// 返回 `(task, claim_token)`；没任务时 `None`。
pub fn claim_next(
    conn: &mut Connection,
    worker: &str,
    now: i64,
) -> rusqlite::Result<Option<(Task, String)>> {
    reap_expired(conn, now)?;
    let token = format!("clm_{}", uuid::Uuid::new_v4().simple());
    let tx = conn.transaction()?;
    // 先挑一条。`UPDATE ... WHERE id = (...)` 把「挑」和「占」压成一条语句，
    // 两个 Worker 同时进来时只有一个能把 status 从 queued 改成 working。
    let changed = tx.execute(
        "UPDATE tasks
            SET status = 'working',
                claimed_by = ?1,
                claim_token = ?2,
                heartbeat_at = ?3,
                lease_until = ?3 + (CASE
                    WHEN eta_at IS NOT NULL AND eta_at > ?3
                    THEN MAX(eta_at - ?3, 0) + ?4
                    ELSE ?5
                END),
                attempts = attempts + 1,
                updated_at = ?3,
                version = version + 1
          WHERE id = (
                SELECT id FROM tasks
                 WHERE status = 'queued'
                   AND (peer IS NULL OR peer = ?6)
                 ORDER BY priority DESC, created_at ASC
                 LIMIT 1
          )
            AND status = 'queued'",
        params![
            worker,
            token,
            now,
            LEASE_GRACE.as_millis() as i64,
            DEFAULT_LEASE.as_millis() as i64,
            // 这里传 worker 本身作为「目标」——只有当 peer 为空或等于 worker 时才领。
            worker,
        ],
    )?;
    if changed == 0 {
        tx.rollback()?;
        return Ok(None);
    }
    // SQLite 没有直接拿到刚更新的 id，按 claim_token 反查：令牌是这次生成的，
    // 不可能有第二条。
    let task: Option<Task> = tx
        .query_row(
            "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                    created_at, updated_at, claimed_by, attempts, max_attempts,
                    progress, question, result, error, parent_session_id,
                    completed_at, version
               FROM tasks WHERE claim_token = ?1 AND claimed_by = ?2
               LIMIT 1",
            params![token, worker],
            task_from_row,
        )
        .optional()?;
    let Some(task) = task else {
        tx.rollback()?;
        return Ok(None);
    };
    event(&tx, &task.id, "claimed", Some(worker), None)?;
    // 租约按 ETA 加长：`lease_until` 已经在 UPDATE 里算好，这里只把任务读出来。
    tx.commit()?;
    Ok(Some((task, token)))
}

/// 把过期的 `working` 放回队列。`input_required` 不动。
pub fn reap_expired(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    // 先处理已经用完重试次数的：标失败，别让它无限转。
    let failed = conn.execute(
        "UPDATE tasks
            SET status = 'failed',
                error = COALESCE(error, 'Worker 租约到期，重试次数已用完'),
                answer = NULL,
                completed_at = ?1,
                updated_at = ?1,
                version = version + 1
          WHERE status = 'working'
            AND lease_until IS NOT NULL AND lease_until < ?1
            AND attempts >= max_attempts",
        params![now],
    )?;
    let requeued = conn.execute(
        "UPDATE tasks
            SET status = 'queued',
                claimed_by = NULL,
                claim_token = NULL,
                lease_until = NULL,
                heartbeat_at = NULL,
                answer = NULL,
                updated_at = ?1,
                version = version + 1
          WHERE status = 'working'
            AND lease_until IS NOT NULL AND lease_until < ?1
            AND attempts < max_attempts",
        params![now],
    )?;
    if failed + requeued > 0 {
        // 只记一条汇总事件，避免每次轮询都刷一批。
        let _ = conn.execute(
            "INSERT INTO task_events (task_id, kind, message, created_at)
             SELECT id, 'expired', '租约到期，任务已回收', ?1
               FROM tasks
              WHERE status IN ('queued', 'failed')
                AND updated_at = ?1
                AND attempts > 0",
            params![now],
        );
    }
    Ok(failed + requeued)
}

fn ensure_cap(label: &str, text: Option<&str>, max: usize, hint: &str) -> Result<(), String> {
    let Some(text) = text else {
        return Ok(());
    };
    let count = text.chars().count();
    if count > max {
        return Err(format!("{label}太长（{count} 字，上限 {max} 字）。{hint}"));
    }
    Ok(())
}

/// Worker 交回进度或结果。
#[allow(clippy::too_many_arguments)]
pub fn submit(
    conn: &Connection,
    worker: &str,
    task_id: &str,
    claim_token: &str,
    status: &str,
    progress: Option<&str>,
    result: Option<&str>,
    error: Option<&str>,
    question: Option<&str>,
    eta_at: Option<i64>,
    artifacts: &[(String, Option<String>, Option<String>, Option<i64>)],
) -> Result<Task, String> {
    let now = crate::db::now_ms();
    let current = get(conn, task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "找不到这个任务。".to_string())?;
    if current.claimed_by.as_deref() != Some(worker) {
        return Err("这个任务不是由你领取的。重新调用 relay_work_next 看看当前状态。".into());
    }
    let token_ok: bool = conn
        .query_row(
            "SELECT claim_token = ?1 FROM tasks WHERE id = ?2",
            params![claim_token, task_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !token_ok {
        return Err("领取令牌不对（任务可能已被回收或转给别的 Worker）。\
                    重新调用 relay_work_next 领取当前任务。"
            .into());
    }
    if current.is_finished() {
        return Err("这个任务已经结束了，不用再交卷。重新调用 relay_work_next 领下一条。".into());
    }

    match status {
        STATUS_WORKING => {
            if current.is_finished() {
                return Err("这个任务已经结束了。".into());
            }
            ensure_cap(
                "progress",
                progress,
                MAX_PROGRESS_CHARS,
                "只写当前进展的一小段，细节留到最终 result 里。",
            )?;
            let lease = lease_for(eta_at.or(current.eta_at), now);
            conn.execute(
                "UPDATE tasks
                    SET status = 'working',
                        progress = COALESCE(?1, progress),
                        eta_at = COALESCE(?2, eta_at),
                        lease_until = ?3,
                        heartbeat_at = ?4,
                        updated_at = ?4,
                        version = version + 1
                  WHERE id = ?5",
                params![progress, eta_at, lease, now, task_id],
            )
            .map_err(|e| e.to_string())?;
            // 心跳不写事件流水：最新进度已经在 `tasks.progress` 里，流水只留
            // 状态迁移，避免长期任务把 `task_events` 刷大。
        }
        STATUS_INPUT_REQUIRED => {
            let Some(question) = question.filter(|q| !q.trim().is_empty()) else {
                return Err("status=input_required 时必须给 question。".into());
            };
            ensure_cap(
                "question",
                Some(question),
                MAX_QUESTION_CHARS,
                "只写需要 Kivai 决定的部分，背景放在 progress 里。",
            )?;
            ensure_cap(
                "progress",
                progress,
                MAX_PROGRESS_CHARS,
                "只写当前进展的一小段，细节留到最终 result 里。",
            )?;
            // 等 Kivai 回答可能很久：租约给足，且不参与过期回收。
            conn.execute(
                "UPDATE tasks
                    SET status = 'input_required',
                        question = ?1,
                        answer = NULL,
                        progress = COALESCE(?2, progress),
                        eta_at = COALESCE(?3, eta_at),
                        lease_until = ?4,
                        heartbeat_at = ?5,
                        updated_at = ?5,
                        input_delivered_at = NULL,
                        version = version + 1
                  WHERE id = ?6",
                params![
                    question,
                    progress,
                    eta_at,
                    now + MAX_LEASE.as_millis() as i64,
                    now,
                    task_id
                ],
            )
            .map_err(|e| e.to_string())?;
            event(conn, task_id, "question", Some(question), None).map_err(|e| e.to_string())?;
        }
        STATUS_COMPLETED | STATUS_FAILED => {
            let (label, text, hint) = if status == STATUS_COMPLETED {
                ("result", result, "把正文写成文件，交文件路径和摘要。")
            } else {
                ("error", error, "把详细材料写成文件，交路径和简短原因。")
            };
            ensure_cap(label, text, MAX_RESULT_CHARS, hint)?;
            // completed 允许用 progress 兜底当结果，所以这里也按结果的上限判断；
            // 不能按心跳的 4K 截，否则老实的 Worker 会被误拒。
            ensure_cap("progress", progress, MAX_RESULT_CHARS, hint)?;
            let body = result.or(progress);
            if status == STATUS_COMPLETED && body.is_none() {
                return Err("status=completed 时必须给 result（或至少给 progress）。".into());
            }
            conn.execute(
                "UPDATE tasks
                    SET status = ?1,
                        result = ?2,
                        error = ?3,
                        question = NULL,
                        answer = NULL,
                        progress = COALESCE(?4, progress),
                        eta_at = COALESCE(?5, eta_at),
                        lease_until = NULL,
                        heartbeat_at = NULL,
                        completed_at = ?6,
                        updated_at = ?6,
                        delivered_at = NULL,
                        ignored_at = NULL,
                        version = version + 1
                  WHERE id = ?7",
                params![
                    status,
                    if status == STATUS_COMPLETED { body } else { None },
                    if status == STATUS_FAILED {
                        error.or(body)
                    } else {
                        None
                    },
                    progress,
                    eta_at,
                    now,
                    task_id
                ],
            )
            .map_err(|e| e.to_string())?;
            event(
                conn,
                task_id,
                if status == STATUS_COMPLETED {
                    "result"
                } else {
                    "error"
                },
                body.or(error),
                None,
            )
            .map_err(|e| e.to_string())?;
            for (name, mime, path, size) in artifacts {
                conn.execute(
                    "INSERT INTO task_artifacts (task_id, name, mime, path, size, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![task_id, name, mime, path, size, now],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        other => {
            return Err(format!(
                "不认识的 status「{other}」；只能是 working / input_required / completed / failed。"
            ));
        }
    }
    get(conn, task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务更新后读不回来。".to_string())
}

/// Kivai 回答 Worker 的问题。
pub fn answer(conn: &Connection, task_id: &str, text: &str) -> Result<Task, String> {
    let now = crate::db::now_ms();
    let current = get(conn, task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "找不到这个任务。".to_string())?;
    if current.status != STATUS_INPUT_REQUIRED {
        return Err("这个任务现在没有在等回答。".into());
    }
    // 回答单独放在 `answer` 里，不写 `progress`：Worker 交心跳时
    // `progress = COALESCE(...)` 不会把答案冲掉。Worker 下次 `relay_work_next`
    // 会在 `answer` 字段里看到它，直到交卷或重新提问。
    conn.execute(
        "UPDATE tasks
            SET status = 'working',
                question = NULL,
                answer = ?1,
                lease_until = ?2,
                heartbeat_at = ?3,
                updated_at = ?3,
                version = version + 1
          WHERE id = ?4",
        params![text, now + MAX_LEASE.as_millis() as i64, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    event(conn, task_id, "answer", Some(text), None).map_err(|e| e.to_string())?;
    get(conn, task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务更新后读不回来。".to_string())
}

/// 还没被 Worker 消化的回答。只有 `relay_work_next` 需要它，所以不塞进 `Task`
/// 的公共形状里（前端和编排侧看到的任务字段保持不变）。
pub fn answer_of(conn: &Connection, task_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT answer FROM tasks WHERE id = ?1",
        params![task_id],
        |r| r.get(0),
    )
    .optional()
    .map(|v| v.flatten())
}

/// 取消一条还没结束的任务。`by` 只用于事件记录（kivai / user / worker）。
pub fn cancel(conn: &Connection, task_id: &str, reason: Option<&str>, by: &str) -> Result<Task, String> {
    let now = crate::db::now_ms();
    let current = get(conn, task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "找不到这个任务。".to_string())?;
    if current.is_finished() {
        return Ok(current);
    }
    conn.execute(
        "UPDATE tasks
            SET status = 'canceled',
                error = COALESCE(?1, error),
                answer = NULL,
                completed_at = ?2,
                updated_at = ?2,
                lease_until = NULL,
                claim_token = NULL,
                version = version + 1
          WHERE id = ?3",
        params![reason, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    event(conn, task_id, "canceled", reason.or(Some(by)), None).map_err(|e| e.to_string())?;
    get(conn, task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务更新后读不回来。".to_string())
}

/// 取消某会话派出去、还没结束的全部任务（删会话/删项目时用）。
///
/// 只碰 `queued` / `working` / `input_required`；终态任务不动，仍按 7 天策略
/// 走墓碑。逐条记 `canceled` 事件，和单条 [`cancel`] 保持同一套账。
///
/// `claim_token` 不清：迟到的交卷要先过令牌检查，才能走到「任务已经结束」；
/// 清掉会变成「令牌不对」，让对端误以为任务被转走了。状态已经是 `canceled`，
/// 留着令牌也不会被重新领取。
pub fn cancel_for_session(
    conn: &Connection,
    session_id: &str,
    reason: &str,
) -> rusqlite::Result<usize> {
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM tasks
              WHERE parent_session_id = ?1
                AND status IN ('queued', 'working', 'input_required')
                AND ignored_at IS NULL
                AND tombstoned_at IS NULL",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    if ids.is_empty() {
        return Ok(0);
    }

    let now = crate::db::now_ms();
    let tx = conn.unchecked_transaction()?;
    let mut count = 0;
    for id in &ids {
        let changed = tx.execute(
            "UPDATE tasks
                SET status = 'canceled',
                    error = COALESCE(error, ?1),
                    question = NULL,
                    answer = NULL,
                    -- 会话/项目都没了，看板不再显示这条无主任务；行本身留着，
                    -- 迟到的交卷仍会得到「任务已经结束」，清理也会照常扫到。
                    ignored_at = ?2,
                    lease_until = NULL,
                    heartbeat_at = NULL,
                    delivering_at = NULL,
                    input_delivering_at = NULL,
                    completed_at = ?2,
                    updated_at = ?2,
                    version = version + 1
              WHERE id = ?3
                AND status IN ('queued', 'working', 'input_required')",
            params![reason, now, id],
        )?;
        if changed > 0 {
            event(&tx, id, "canceled", Some(reason), None)?;
            count += 1;
        }
    }
    tx.commit()?;
    Ok(count)
}

/// 会话/项目删除时，把这条会话名下**已经结束**的任务整行删掉。
///
/// 只删 Kivai 自己的记录：`tasks` 行、事件流水和产物元数据。产物文件是对端
/// Agent 应用自己的东西，Kivai 从来没拷过，也不该替它删。还没结束的任务不
/// 走这里——先由 [`cancel_for_session`] 取消，让对端迟到的交卷得到「任务已经
/// 结束」，过 7 天再由每日清理整行删掉。
pub fn purge_finished_for_session(
    conn: &Connection,
    session_id: &str,
) -> rusqlite::Result<usize> {
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM tasks
              WHERE parent_session_id = ?1
                AND status IN ('completed', 'failed', 'canceled')",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    purge_tasks(conn, &ids)
}

/// 按 id 整行删任务，连带事件和产物元数据（磁盘文件不动）。
///
/// 看板发现「会话已经不在了」的遗留终态任务时也用它兜底。
pub fn purge_tasks(conn: &Connection, ids: &[String]) -> rusqlite::Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let mut purged = 0;
    for id in ids {
        tx.execute("DELETE FROM task_events WHERE task_id = ?1", params![id])?;
        tx.execute("DELETE FROM task_artifacts WHERE task_id = ?1", params![id])?;
        purged += tx.execute("DELETE FROM tasks WHERE id = ?1", params![id])?;
    }
    tx.commit()?;
    Ok(purged)
}

/// 到点催问：如果已经过了 ETA，保证至少有一条 `query` 事件。
pub fn ensure_query_event(conn: &Connection, task: &Task) -> rusqlite::Result<bool> {
    let Some(eta) = task.eta_at else {
        return Ok(false);
    };
    let now = crate::db::now_ms();
    if now < eta {
        return Ok(false);
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM task_events
             WHERE task_id = ?1 AND kind = 'query' AND created_at >= ?2
         )",
        params![task.id, eta],
        |r| r.get(0),
    )?;
    if !exists {
        event(
            conn,
            &task.id,
            "query",
            Some("预计完成时间已到，询问进度"),
            None,
        )?;
    }
    Ok(!exists)
}

/// 到期但还没投递给 Kivai 的结果。
pub fn pending_results(conn: &Connection) -> rusqlite::Result<Vec<Task>> {
    let now = crate::db::now_ms();
    let mut stmt = conn.prepare(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version
           FROM tasks
          WHERE status IN ('completed', 'failed')
            AND delivered_at IS NULL
            AND ignored_at IS NULL
            AND tombstoned_at IS NULL
            AND (delivering_at IS NULL OR delivering_at < ?1 - ?2)
          ORDER BY completed_at ASC",
    )?;
    let rows = stmt.query_map(params![now, DELIVERY_CLAIM_TTL_MS], task_from_row)?;
    rows.collect()
}

/// 还没投递给 Kivai 的问题。
pub fn pending_questions(conn: &Connection) -> rusqlite::Result<Vec<Task>> {
    let now = crate::db::now_ms();
    let mut stmt = conn.prepare(
        "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                created_at, updated_at, claimed_by, attempts, max_attempts,
                progress, question, result, error, parent_session_id,
                completed_at, version
           FROM tasks
          WHERE status = 'input_required'
            AND input_delivered_at IS NULL
            AND ignored_at IS NULL
            AND tombstoned_at IS NULL
            AND (input_delivering_at IS NULL OR input_delivering_at < ?1 - ?2)
          ORDER BY updated_at ASC",
    )?;
    let rows = stmt.query_map(params![now, DELIVERY_CLAIM_TTL_MS], task_from_row)?;
    rows.collect()
}

/// 一次投递认领是新投递，还是一次过期后的重投。
///
/// 只有重投才需要去会话里查「上次是不是已经写进去了」；新投递如果也查，
/// 同一条任务前后投过完全一样的问题正文时会被误判成已投递。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryClaim {
    Fresh,
    Retry,
}

/// 原子地认领投递权。`None` 表示没抢到（或已经投过）。
///
/// 只写 `delivering_at`，**不写** `delivered_at`：写会话成功后再调
/// [`mark_delivered`]；写失败调 [`release_delivery`] 让下一轮重试。进程如果
/// 在两步之间退出，`delivering_at` 超过 [`DELIVERY_CLAIM_TTL_MS`] 后视为过期，
/// 重新可投，并返回 [`DeliveryClaim::Retry`]。
pub fn claim_delivery(
    conn: &Connection,
    task_id: &str,
) -> rusqlite::Result<Option<DeliveryClaim>> {
    let now = crate::db::now_ms();
    let previous: Option<i64> = conn
        .query_row(
            "SELECT delivering_at FROM tasks WHERE id = ?1",
            params![task_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let retry = previous
        .map(|at| at < now - DELIVERY_CLAIM_TTL_MS)
        .unwrap_or(false);
    let n = conn.execute(
        "UPDATE tasks SET delivering_at = ?1
          WHERE id = ?2
            AND delivered_at IS NULL
            AND ignored_at IS NULL
            AND (delivering_at IS NULL OR delivering_at < ?1 - ?3)",
        params![now, task_id, DELIVERY_CLAIM_TTL_MS],
    )?;
    Ok((n == 1).then_some(if retry {
        DeliveryClaim::Retry
    } else {
        DeliveryClaim::Fresh
    }))
}

/// 结果已经落进会话：正式标记完成，不再重投。
pub fn mark_delivered(conn: &Connection, task_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE tasks SET delivered_at = ?1, delivering_at = NULL
          WHERE id = ?2 AND delivered_at IS NULL",
        params![crate::db::now_ms(), task_id],
    )?;
    Ok(())
}

/// 这一次没写进去：撤回认领，下一轮重试。
pub fn release_delivery(conn: &Connection, task_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE tasks SET delivering_at = NULL
          WHERE id = ?1 AND delivered_at IS NULL",
        params![task_id],
    )?;
    Ok(())
}

/// 认领「这个问题还没有投递过」。语义同 [`claim_delivery`]。
pub fn claim_question_delivery(
    conn: &Connection,
    task_id: &str,
) -> rusqlite::Result<Option<DeliveryClaim>> {
    let now = crate::db::now_ms();
    let previous: Option<i64> = conn
        .query_row(
            "SELECT input_delivering_at FROM tasks WHERE id = ?1",
            params![task_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let retry = previous
        .map(|at| at < now - DELIVERY_CLAIM_TTL_MS)
        .unwrap_or(false);
    let n = conn.execute(
        "UPDATE tasks SET input_delivering_at = ?1
          WHERE id = ?2
            AND input_delivered_at IS NULL
            AND ignored_at IS NULL
            AND (input_delivering_at IS NULL OR input_delivering_at < ?1 - ?3)",
        params![now, task_id, DELIVERY_CLAIM_TTL_MS],
    )?;
    Ok((n == 1).then_some(if retry {
        DeliveryClaim::Retry
    } else {
        DeliveryClaim::Fresh
    }))
}

/// 问题已经落进会话。
pub fn mark_question_delivered(conn: &Connection, task_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE tasks SET input_delivered_at = ?1, input_delivering_at = NULL
          WHERE id = ?2 AND input_delivered_at IS NULL",
        params![crate::db::now_ms(), task_id],
    )?;
    Ok(())
}

/// 问题这一次没写进去：撤回认领。
pub fn release_question_delivery(conn: &Connection, task_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE tasks SET input_delivering_at = NULL
          WHERE id = ?1 AND input_delivered_at IS NULL",
        params![task_id],
    )?;
    Ok(())
}

/// 插件被关掉时，把还没投递的结果/问题统统作废。
///
/// **只作废「还没投递」的那一批**：已经落进会话历史的结果不删——那是用户看过的
/// 内容，删掉等于篡改历史。Kivai 进程关闭不算插件禁用，所以这里不会在退出时跑。
///
/// 未送达的问题会直接改成 `canceled`：它不再是「等 Kivai 回答」，也不该在插件
/// 重新打开后被 Worker 当成活任务领回去（它永远不会被回答，也不属于终态，清理
/// 也够不着）。保留 `claimed_by`/`claim_token`，让迟到的交卷仍然得到「已经结束」。
pub fn ignore_pending(conn: &Connection) -> rusqlite::Result<usize> {
    let now = crate::db::now_ms();
    let finished = conn.execute(
        "UPDATE tasks
            SET ignored_at = ?1
          WHERE ignored_at IS NULL
            AND status IN ('completed', 'failed')
            AND delivered_at IS NULL",
        params![now],
    )?;
    let questions = conn.execute(
        "UPDATE tasks
            SET status = 'canceled',
                error = COALESCE(error, '中转插件关闭，问题没有送达'),
                question = NULL,
                answer = NULL,
                completed_at = ?1,
                updated_at = ?1,
                ignored_at = ?1,
                lease_until = NULL,
                heartbeat_at = NULL,
                input_delivering_at = NULL,
                version = version + 1
          WHERE status = 'input_required'
            AND input_delivered_at IS NULL
            AND ignored_at IS NULL",
        params![now],
    )?;
    Ok(finished + questions)
}

/// 一次清理的结果，只用于日志。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanupStats {
    pub tombstoned: usize,
    pub purged: usize,
    pub progress_events: usize,
    pub tombstoned_events: usize,
    pub tombstoned_artifacts: usize,
}

/// 每日清理：终态任务满 7 天且已投递/已作废后变墓碑，进度心跳一律删除。
///
/// 返回 `None` 表示还没到下一次清理时间。时间记在 `meta.last_cleanup_at`，
/// 所以重启不会把清理频率打乱；首次运行（没有这个键）会立刻清一次。
///
/// 只碰终态：`queued`/`working`/`input_required` 无论多老都不清理。墓碑保留
/// `claimed_by`/`claim_token`，让对端迟到的重复交卷仍然得到「任务已经结束」。
/// 会话/项目删除留下的无主终态（`ignored_at` 非空）没有会话能再看到，满 7 天
/// 整行删掉，不再保留墓碑。
pub fn cleanup_if_due(
    conn: &mut Connection,
    now: i64,
) -> rusqlite::Result<Option<CleanupStats>> {
    let last = meta_i64(conn, "last_cleanup_at").unwrap_or(0);
    if last > 0 && now - last < CLEANUP_INTERVAL_MS {
        return Ok(None);
    }
    let cutoff = now - CLEANUP_RETENTION_MS;
    let tx = conn.transaction()?;
    // 会话没了，迟到的交卷也早就过了宽限期：整行删除，连带事件和产物元数据。
    // 产物文件在对端自己的目录里，不归 Kivai 管，不碰。
    let orphan_sql = "SELECT id FROM tasks
                       WHERE ignored_at IS NOT NULL
                         AND status IN ('completed', 'failed', 'canceled')
                         AND completed_at IS NOT NULL
                         AND completed_at < ?1";
    tx.execute(
        &format!("DELETE FROM task_events WHERE task_id IN ({orphan_sql})"),
        params![cutoff],
    )?;
    tx.execute(
        &format!("DELETE FROM task_artifacts WHERE task_id IN ({orphan_sql})"),
        params![cutoff],
    )?;
    let purged = tx.execute(
        &format!("DELETE FROM tasks WHERE id IN ({orphan_sql})"),
        params![cutoff],
    )?;
    // `completed_at` 一定在终态时写；再按「已投递或已作废」兜一层，保证不会
    // 把还没送到会话里的结果清掉。取消的任务没有投递步骤，直接算作已作废。
    let tombstoned = tx.execute(
        "UPDATE tasks
            SET title = '（已清理）',
                instructions = '',
                payload = NULL,
                progress = NULL,
                question = NULL,
                answer = NULL,
                result = NULL,
                error = NULL,
                eta_at = NULL,
                web_enabled = 0,
                tombstoned_at = ?1,
                version = version + 1
          WHERE id IN (
                SELECT id FROM tasks
                 WHERE tombstoned_at IS NULL
                   AND status IN ('completed', 'failed', 'canceled')
                   AND completed_at IS NOT NULL
                   AND completed_at < ?2
                   AND (status = 'canceled'
                        OR delivered_at IS NOT NULL
                        OR ignored_at IS NOT NULL)
                 ORDER BY completed_at ASC
                 LIMIT ?3
          )",
        params![now, cutoff, CLEANUP_BATCH],
    )?;
    // 进度心跳不保留；旧库里已经写下的一并清掉。
    let progress_events = tx.execute("DELETE FROM task_events WHERE kind = 'progress'", [])?;
    // 墓碑只需要 id/状态/时间：它名下的事件和产物元数据一起删。
    let tombstoned_events = tx.execute(
        "DELETE FROM task_events
          WHERE task_id IN (SELECT id FROM tasks WHERE tombstoned_at IS NOT NULL)",
        [],
    )?;
    let tombstoned_artifacts = tx.execute(
        "DELETE FROM task_artifacts
          WHERE task_id IN (SELECT id FROM tasks WHERE tombstoned_at IS NOT NULL)",
        [],
    )?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('last_cleanup_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![now.to_string()],
    )?;
    tx.commit()?;
    Ok(Some(CleanupStats {
        tombstoned,
        purged,
        progress_events,
        tombstoned_events,
        tombstoned_artifacts,
    }))
}

fn meta_i64(conn: &Connection, key: &str) -> Option<i64> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| v.parse().ok())
}

/// 租约时长：至少默认值；ETA 更远时按 ETA + 宽限，封顶 24 小时。
fn lease_for(eta_at: Option<i64>, now: i64) -> i64 {
    let default = DEFAULT_LEASE.as_millis() as i64;
    let grace = LEASE_GRACE.as_millis() as i64;
    let max = MAX_LEASE.as_millis() as i64;
    match eta_at {
        Some(eta) if eta > now => (eta - now + grace).min(max),
        _ => default.min(max),
    }
}

/// 事件流水只记状态迁移，不保存正文副本——正文已经在 `tasks` 对应列里，再存
/// 一份会让一条 512K 的结果/问题在库里翻倍。这里只留一个短摘要方便排查。
const EVENT_MESSAGE_CHARS: usize = 240;

fn event(
    conn: &Connection,
    task_id: &str,
    kind: &str,
    message: Option<&str>,
    data: Option<&str>,
) -> rusqlite::Result<()> {
    let message = message.map(|text| {
        if text.chars().count() <= EVENT_MESSAGE_CHARS {
            text.to_string()
        } else {
            let head: String = text.chars().take(EVENT_MESSAGE_CHARS).collect();
            format!("{head}…")
        }
    });
    conn.execute(
        "INSERT INTO task_events (task_id, kind, message, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![task_id, kind, message, data, crate::db::now_ms()],
    )?;
    Ok(())
}

pub(crate) fn task_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let payload: Option<String> = r.get(3)?;
    Ok(Task {
        id: r.get(0)?,
        title: r.get(1)?,
        instructions: r.get(2)?,
        payload: payload.and_then(|s| serde_json::from_str(&s).ok()),
        peer: r.get(4)?,
        status: r.get(5)?,
        priority: r.get(6)?,
        eta_at: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
        claimed_by: r.get(10)?,
        attempts: r.get(11)?,
        max_attempts: r.get(12)?,
        progress: r.get(13)?,
        question: r.get(14)?,
        result: r.get(15)?,
        error: r.get(16)?,
        parent_session_id: r.get(17)?,
        completed_at: r.get(18)?,
        version: r.get(19)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let path = std::env::temp_dir().join(format!(
            "kivai-relay-test-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        let conn = open(&path).expect("open");
        let _ = std::fs::remove_file(&path);
        conn
    }

    fn new_task() -> NewTask {
        NewTask {
            title: "写一份摘要".into(),
            instructions: "把这三篇文章合成 300 字。".into(),
            payload: None,
            peer: Some("workbuddy".into()),
            priority: 0,
            eta_at: Some(crate::db::now_ms() + 60_000),
            max_attempts: 3,
            parent_session_id: Some("s1".into()),
            web_enabled: false,
        }
    }

    #[test]
    fn claim_is_exclusive() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let now = crate::db::now_ms();
        let first = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        assert_eq!(first.0.id, task.id);
        assert!(claim_next(&mut c, "workbuddy", now).expect("claim2").is_none());
    }

    #[test]
    fn peer_filter_works() {
        let mut c = conn();
        create(&c, new_task()).expect("create");
        assert!(claim_next(&mut c, "doubao", crate::db::now_ms())
            .expect("claim")
            .is_none());
    }

    #[test]
    fn submit_completed_and_delivery_is_once() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("做完了"),
            None,
            None,
            None,
            &[],
        )
        .expect("submit");
        assert!(claim_delivery(&c, &task.id).expect("deliver").is_some());
        assert!(claim_delivery(&c, &task.id).expect("deliver again").is_none());
        assert!(pending_results(&c).expect("pending").is_empty());
    }

    #[test]
    fn stale_token_is_rejected() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (_claimed, _token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        let err = submit(
            &c,
            "workbuddy",
            &task.id,
            "clm_wrong",
            STATUS_COMPLETED,
            None,
            Some("x"),
            None,
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("令牌"));
    }

    #[test]
    fn disable_ignores_undelivered_only() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("结果"),
            None,
            None,
            None,
            &[],
        )
        .expect("submit");
        assert_eq!(ignore_pending(&c).expect("ignore"), 1);
        assert!(pending_results(&c).expect("pending").is_empty());
        assert_eq!(get(&c, &task.id).expect("get").unwrap().status, STATUS_COMPLETED);
    }

    #[test]
    fn board_hiding_only_touches_finished_tasks() {
        let mut c = conn();
        let queued = create(&c, new_task()).expect("create");
        // 进行中的任务不接清理
        assert!(!hide_from_board(&c, &queued.id).expect("hide queued"));

        let done = create(&c, new_task()).expect("create");
        create(&c, new_task()).expect("create");
        // 把后两条做完（领到哪条不确定，做完两条就行）
        for _ in 0..2 {
            let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
                .expect("claim")
                .unwrap();
            submit(
                &c,
                "workbuddy",
                &claimed.id,
                &token,
                STATUS_COMPLETED,
                None,
                Some("完成"),
                None,
                None,
                None,
                &[],
            )
            .expect("submit");
        }

        assert_eq!(board_visible(&c).expect("board").len(), 3);
        assert!(hide_from_board(&c, &done.id).expect("hide finished"));
        let visible = board_visible(&c).expect("board");
        assert_eq!(visible.len(), 2);
        assert!(!visible.iter().any(|task| task.id == done.id));
        // 记录还在；模型的中转工具清单也照旧看得到
        assert_eq!(
            get(&c, &done.id).expect("get").unwrap().status,
            STATUS_COMPLETED
        );
        assert_eq!(all_visible(&c).expect("all").len(), 3);
    }

    #[test]
    fn board_broom_clears_every_finished_task() {
        let mut c = conn();
        create(&c, new_task()).expect("create"); // 留一条进行中的
        create(&c, new_task()).expect("create");
        create(&c, new_task()).expect("create");
        for _ in 0..2 {
            let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
                .expect("claim")
                .unwrap();
            submit(
                &c,
                "workbuddy",
                &claimed.id,
                &token,
                STATUS_COMPLETED,
                None,
                Some("完成"),
                None,
                None,
                None,
                &[],
            )
            .expect("submit");
        }
        assert_eq!(hide_finished_from_board(&c).expect("hide"), 2);
        assert_eq!(board_visible(&c).expect("board").len(), 1);
        // 一条都没被删掉，只是看板不显示
        assert_eq!(all_visible(&c).expect("all").len(), 3);
        assert_eq!(hide_finished_from_board(&c).expect("hide again"), 0);
    }

    fn age(c: &Connection, task_id: &str, completed_at: i64) {
        c.execute(
            "UPDATE tasks SET completed_at = ?1 WHERE id = ?2",
            params![completed_at, task_id],
        )
        .expect("age");
    }

    fn kinds(c: &Connection, task_id: &str) -> Vec<String> {
        let mut stmt = c
            .prepare("SELECT kind FROM task_events WHERE task_id = ?1 ORDER BY id")
            .expect("prepare");
        stmt.query_map(params![task_id], |r| r.get(0))
            .expect("query")
            .collect::<rusqlite::Result<Vec<String>>>()
            .expect("collect")
    }

    #[test]
    fn cleanup_tombstones_old_delivered_terminal_only() {
        let mut c = conn();
        let now = crate::db::now_ms();
        let old = now - CLEANUP_RETENTION_MS - 1;

        // 已投递的 completed：应墓碑。
        let delivered = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("结果正文"),
            None,
            None,
            None,
            &[],
        )
        .expect("submit");
        assert!(claim_delivery(&c, &delivered.id).expect("deliver").is_some());
        mark_delivered(&c, &delivered.id).expect("mark delivered");
        age(&c, &delivered.id, old);

        // 同一会话里还有一条没投递的 failed：不能动。
        let undelivered = create(&c, new_task()).expect("create");
        let (u, utoken) = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        submit(
            &c,
            "workbuddy",
            &u.id,
            &utoken,
            STATUS_FAILED,
            None,
            None,
            Some("失败原因"),
            None,
            None,
            &[],
        )
        .expect("submit");
        age(&c, &undelivered.id, old);

        // 还在等回答的：不是终态，不能动。
        let asking = create(&c, new_task()).expect("create");
        let (a, atoken) = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        submit(
            &c,
            "workbuddy",
            &a.id,
            &atoken,
            STATUS_INPUT_REQUIRED,
            None,
            None,
            None,
            Some("选哪个？"),
            None,
            &[],
        )
        .expect("submit");

        let stats = cleanup_if_due(&mut c, now).expect("cleanup").expect("due");
        assert_eq!(stats.tombstoned, 1);

        let t = get(&c, &delivered.id).expect("get").unwrap();
        assert_eq!(t.status, STATUS_COMPLETED);
        assert_eq!(t.title, "（已清理）");
        assert!(t.instructions.is_empty());
        assert!(t.result.is_none());
        // 领取信息留着：晚到的重复交卷还要靠它走到「已经结束」。
        assert_eq!(t.claimed_by.as_deref(), Some("workbuddy"));
        assert!(kinds(&c, &delivered.id).is_empty());

        let err = submit(
            &c,
            "workbuddy",
            &delivered.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("又交一次"),
            None,
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("已经结束"), "实际错误：{err}");

        // 没投递的 failed 和等回答的 input_required 原样保留。
        assert_eq!(
            get(&c, &undelivered.id).expect("get").unwrap().error.as_deref(),
            Some("失败原因")
        );
        let a2 = get(&c, &asking.id).expect("get").unwrap();
        assert_eq!(a2.status, STATUS_INPUT_REQUIRED);
        assert_eq!(a2.question.as_deref(), Some("选哪个？"));

        // 看板/会话列表不再显示墓碑。
        assert_eq!(for_session(&c, "s1").expect("list").len(), 2);

        // 一天内不会再跑。
        assert!(cleanup_if_due(&mut c, now + 60_000).expect("cleanup").is_none());
    }

    #[test]
    fn heartbeats_do_not_grow_events_and_cleanup_purges_old_ones() {
        let mut c = conn();
        let now = crate::db::now_ms();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_WORKING,
            Some("做到一半"),
            None,
            None,
            None,
            None,
            &[],
        )
        .expect("working");

        // 心跳只更新 progress 字段，不再写事件。
        assert!(!kinds(&c, &task.id).iter().any(|k| k == "progress"));
        assert_eq!(
            get(&c, &task.id).expect("get").unwrap().progress.as_deref(),
            Some("做到一半")
        );

        // 模拟旧版本留下的心跳事件，清理要能带走。
        c.execute(
            "INSERT INTO task_events (task_id, kind, message, created_at)
             VALUES (?1, 'progress', '旧心跳', ?2)",
            params![task.id, now],
        )
        .expect("seed");

        let stats = cleanup_if_due(&mut c, now).expect("cleanup").expect("due");
        assert_eq!(stats.progress_events, 1);
        let ks = kinds(&c, &task.id);
        assert!(!ks.iter().any(|k| k == "progress"));
        assert!(ks.iter().any(|k| k == "created"));
        assert!(ks.iter().any(|k| k == "claimed"));
        // 活动任务本身不受影响。
        assert_eq!(
            get(&c, &task.id).expect("get").unwrap().status,
            STATUS_WORKING
        );
    }

    #[test]
    fn delivery_claim_can_be_released_and_expires() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("结果"),
            None,
            None,
            None,
            &[],
        )
        .expect("submit");

        assert_eq!(
            claim_delivery(&c, &task.id).expect("claim"),
            Some(DeliveryClaim::Fresh)
        );
        assert!(claim_delivery(&c, &task.id).expect("claim twice").is_none());
        assert!(pending_results(&c).expect("pending").is_empty());

        release_delivery(&c, &task.id).expect("release");
        assert_eq!(pending_results(&c).expect("pending").len(), 1);
        assert_eq!(
            claim_delivery(&c, &task.id).expect("claim again"),
            Some(DeliveryClaim::Fresh)
        );

        // 模拟进程在 append 之后、标记之前退出：认领时间写老，允许重投。
        c.execute(
            "UPDATE tasks SET delivering_at = ?1 WHERE id = ?2",
            params![
                crate::db::now_ms() - DELIVERY_CLAIM_TTL_MS - 1,
                task.id
            ],
        )
        .expect("age claim");
        assert_eq!(pending_results(&c).expect("pending").len(), 1);
        assert_eq!(
            claim_delivery(&c, &task.id).expect("claim after expiry"),
            Some(DeliveryClaim::Retry)
        );

        mark_delivered(&c, &task.id).expect("mark");
        assert!(pending_results(&c).expect("pending").is_empty());
        assert!(claim_delivery(&c, &task.id)
            .expect("claim after delivered")
            .is_none());
    }

    #[test]
    fn disable_cancels_undelivered_question_and_worker_loses_it() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_INPUT_REQUIRED,
            None,
            None,
            None,
            Some("选哪个？"),
            None,
            &[],
        )
        .expect("question");

        assert_eq!(ignore_pending(&c).expect("ignore"), 1);
        let t = get(&c, &task.id).expect("get").unwrap();
        assert_eq!(t.status, STATUS_CANCELED);
        assert_eq!(t.question, None);
        assert!(t.error.as_deref().unwrap_or("").contains("没有送达"));
        assert!(active_claim(&c, "workbuddy").expect("active").is_none());
        assert!(pending_questions(&c).expect("pending").is_empty());

        // 迟到的交卷仍然走「任务已经结束」，不是令牌失效。
        let err = submit(
            &c,
            "workbuddy",
            &task.id,
            &token,
            STATUS_WORKING,
            Some("还在做"),
            None,
            None,
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("已经结束"), "实际错误：{err}");
    }

    #[test]
    fn delivered_question_survives_disable() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_INPUT_REQUIRED,
            None,
            None,
            None,
            Some("已经送到会话的问题"),
            None,
            &[],
        )
        .expect("question");
        assert!(claim_question_delivery(&c, &task.id)
            .expect("claim")
            .is_some());
        mark_question_delivered(&c, &task.id).expect("mark");

        assert_eq!(ignore_pending(&c).expect("ignore"), 0);
        let t = get(&c, &task.id).expect("get").unwrap();
        assert_eq!(t.status, STATUS_INPUT_REQUIRED);
        assert_eq!(t.question.as_deref(), Some("已经送到会话的问题"));
        assert!(active_claim(&c, "workbuddy").expect("active").is_some());
    }

    #[test]
    fn answer_survives_heartbeat_and_clears_on_finish() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_WORKING,
            Some("第一阶段"),
            None,
            None,
            None,
            None,
            &[],
        )
        .expect("working");
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_INPUT_REQUIRED,
            None,
            None,
            None,
            Some("选 A 还是 B？"),
            None,
            &[],
        )
        .expect("question");

        answer(&c, &task.id, "选 A").expect("answer");
        assert_eq!(answer_of(&c, &task.id).expect("answer"), Some("选 A".into()));
        assert_eq!(
            get(&c, &task.id).expect("get").unwrap().progress.as_deref(),
            Some("第一阶段")
        );

        // 心跳不会把回答冲掉。
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_WORKING,
            Some("第二阶段"),
            None,
            None,
            None,
            None,
            &[],
        )
        .expect("heartbeat");
        assert_eq!(answer_of(&c, &task.id).expect("answer"), Some("选 A".into()));

        // 交卷后不再需要回答。
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("完成"),
            None,
            None,
            None,
            &[],
        )
        .expect("completed");
        assert!(answer_of(&c, &task.id).expect("answer").is_none());
    }

    #[test]
    fn max_attempts_is_clamped() {
        let c = conn();
        let mut new = new_task();
        new.max_attempts = 0;
        assert_eq!(create(&c, new).expect("create").max_attempts, 1);
        let mut new = new_task();
        new.max_attempts = 999;
        assert_eq!(create(&c, new).expect("create").max_attempts, 10);
    }

    #[test]
    fn cancel_for_session_only_touches_unfinished_tasks_of_that_session() {
        let mut c = conn();
        let now = crate::db::now_ms();
        // 先做一条已完成的（s1），确认终态不会被改。
        let done = create(&c, new_task()).expect("create done");
        let (claimed, token) = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("完成"),
            None,
            None,
            None,
            &[],
        )
        .expect("submit");
        // s1 还有一条已经被领取、正在做；s2 也有一条在排队。
        let working = create(&c, new_task()).expect("create working");
        let (claimed_work, work_token) =
            claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        let mut other = new_task();
        other.parent_session_id = Some("s2".into());
        let elsewhere = create(&c, other).expect("create other");

        assert_eq!(
            cancel_for_session(&c, "s1", "所属会话已删除").expect("cancel"),
            1
        );
        let w = get(&c, &working.id).expect("get").unwrap();
        assert_eq!(w.status, STATUS_CANCELED);
        assert_eq!(w.error.as_deref(), Some("所属会话已删除"));
        assert_eq!(
            get(&c, &done.id).expect("get").unwrap().status,
            STATUS_COMPLETED
        );
        assert_eq!(
            get(&c, &elsewhere.id).expect("get").unwrap().status,
            STATUS_QUEUED
        );
        assert!(kinds(&c, &working.id).iter().any(|k| k == "canceled"));
        // 会话都没了，看板不再显示这条无主任务；行本身还在，迟到的交卷仍能找到。
        assert_eq!(for_session(&c, "s1").expect("list").len(), 1);

        // 迟到的交卷走到「已经结束」，而不是「令牌不对」。
        let err = submit(
            &c,
            "workbuddy",
            &claimed_work.id,
            &work_token,
            STATUS_WORKING,
            Some("还在做"),
            None,
            None,
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("已经结束"), "实际错误：{err}");

        // 已经取消过的不会再算一次。
        assert_eq!(cancel_for_session(&c, "s1", "again").expect("again"), 0);
    }

    #[test]
    fn oversized_submissions_are_rejected_before_any_state_change() {
        let mut c = conn();
        let task = create(&c, new_task()).expect("create");
        let (claimed, token) = claim_next(&mut c, "workbuddy", crate::db::now_ms())
            .expect("claim")
            .unwrap();

        let long_progress = "长".repeat(MAX_PROGRESS_CHARS + 1);
        let err = submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_WORKING,
            Some(&long_progress),
            None,
            None,
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("progress"), "实际错误：{err}");
        assert_eq!(get(&c, &task.id).expect("get").unwrap().progress, None);

        let long_question = "问".repeat(MAX_QUESTION_CHARS + 1);
        let err = submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_INPUT_REQUIRED,
            None,
            None,
            None,
            Some(&long_question),
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("question"), "实际错误：{err}");
        assert_eq!(
            get(&c, &task.id).expect("get").unwrap().status,
            STATUS_WORKING
        );

        let long_result = "结".repeat(MAX_RESULT_CHARS + 1);
        let err = submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some(&long_result),
            None,
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("result"), "实际错误：{err}");
        let t = get(&c, &task.id).expect("get").unwrap();
        assert_eq!(t.status, STATUS_WORKING);
        assert!(t.result.is_none());
        assert!(pending_results(&c).expect("pending").is_empty());
    }

    #[test]
    fn purge_finished_for_session_keeps_records_of_other_sessions_and_unfinished() {
        let mut c = conn();
        let now = crate::db::now_ms();
        let done = create(&c, new_task()).expect("create done");
        let (claimed, token) = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed.id,
            &token,
            STATUS_COMPLETED,
            None,
            Some("完成"),
            None,
            None,
            None,
            &[(
                "结果.txt".into(),
                Some("text/plain".into()),
                Some("C:/other-agent/结果.txt".into()),
                Some(6),
            )],
        )
        .expect("submit done");
        // 同会话还有一条在跑；另一条会话也有一条已结束。
        let working = create(&c, new_task()).expect("create working");
        let _ = claim_next(&mut c, "workbuddy", now).expect("claim working");
        let mut other = new_task();
        other.parent_session_id = Some("s2".into());
        let elsewhere = create(&c, other).expect("create other");
        let (claimed_other, token_other) =
            claim_next(&mut c, "workbuddy", now).expect("claim other").unwrap();
        submit(
            &c,
            "workbuddy",
            &claimed_other.id,
            &token_other,
            STATUS_COMPLETED,
            None,
            Some("完成"),
            None,
            None,
            None,
            &[],
        )
        .expect("submit other");

        assert_eq!(
            purge_finished_for_session(&c, "s1").expect("purge"),
            1
        );
        // 记录、事件、产物元数据一起走；文件路径只是文本，不碰磁盘。
        assert!(get(&c, &done.id).expect("get").is_none());
        assert!(!kinds(&c, &done.id).iter().any(|k| k == "completed"));
        assert!(artifacts_of(&c, &done.id).expect("artifacts").is_empty());
        // 没结束的同会话任务和别的会话都不动。
        assert_eq!(
            get(&c, &working.id).expect("get").unwrap().status,
            STATUS_WORKING
        );
        assert!(get(&c, &elsewhere.id).expect("get").is_some());
    }

    #[test]
    fn cleanup_removes_orphaned_terminal_tasks_after_retention() {
        let mut c = conn();
        let now = crate::db::now_ms();
        create(&c, new_task()).expect("create");
        let _ = claim_next(&mut c, "workbuddy", now).expect("claim").unwrap();
        cancel_for_session(&c, "s1", "所属会话已删除").expect("cancel");
        let canceled = for_session_all(&c).expect("all")[0].id.clone();
        assert_eq!(get(&c, &canceled).expect("get").unwrap().status, STATUS_CANCELED);

        // 还没到 7 天：不动。
        let early = cleanup_if_due(&mut c, now + 60_000).expect("early").unwrap();
        assert_eq!(early.purged, 0);
        assert!(get(&c, &canceled).expect("get").is_some());

        // 过了保留期：无主终态整行删掉。
        let late = now + CLEANUP_RETENTION_MS + CLEANUP_INTERVAL_MS + 1;
        let stats = cleanup_if_due(&mut c, late).expect("late").unwrap();
        assert_eq!(stats.purged, 1);
        assert!(get(&c, &canceled).expect("get").is_none());
    }

    /// 测试用：含 ignored/canceled 的全部任务行。
    fn for_session_all(conn: &Connection) -> rusqlite::Result<Vec<Task>> {
        let mut stmt = conn.prepare(
            "SELECT id, title, instructions, payload, peer, status, priority, eta_at,
                    created_at, updated_at, claimed_by, attempts, max_attempts,
                    progress, question, result, error, parent_session_id,
                    completed_at, version
               FROM tasks WHERE parent_session_id = 's1'",
        )?;
        let rows = stmt.query_map([], task_from_row)?;
        rows.collect()
    }
}
