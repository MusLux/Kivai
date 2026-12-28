//! 日常记忆上的操作标记 → 深度层。
//!
//! 抽取模型给日常行打 `add` / `update` / `delete` / `dedupe` / `promote`，这里的
//! 唯一职责是在开关允许时把它落到深度层，并且和日常行的删除在同一个事务里完成。
//! 总开关或做梦关着时标记原样排队，打开后的下一趟 flush 接上。
//!
//! ## 三条不能破的边界
//!
//! 1. **只动作模型这一轮看见过的目标**。`update` / `delete` / `dedupe` 都带
//!    `mark_target_id` 和抽取时的正文快照；处理前快照对不上（目标被维护合并了、
//!    被别的操作改了）就绝不覆盖：`update` / `dedupe` 降级成普通日常，`delete`
//!    放弃并记日志。内容永远不丢。`promote` 宽一档：目标对不上时不取代、不替换，
//!    但用户信息本身仍然写成 fact——宁可多一条，也不能把用户明确说过的信息丢掉。
//! 2. **深度写入和日常行删除同事务**。写成功、行还在，下一轮会重复记一遍；
//!    行先没了、写失败，内容就直接丢了。两者只能一起成立。
//! 3. **失败不静默**。临时失败（embedding/网络/锁）保留标记、下次再试；累计到
//!    [`MAX_ATTEMPTS`] 之后按操作类型降级，并把原因写进 `dreams`。立即处理完的
//!    日常行会被删掉，dreams 的 `"flush"` 阶段是唯一的事后证据。
//!
//! ## 顺序
//!
//! `delete → update → dedupe → add`，然后 `promote` 单独一趟。删除先做，后面的
//! update 不会去改一条马上要没的条目；新增最后做，它只会合并进仍然 active 的
//! 条目。晋升排在所有普通操作之后：它要替换的 fact 可能是这一趟刚写进去的，
//! 要取代的 chunk 也可能刚被 update 换过——等普通操作都落定再晋升，看到的是
//! 最终状态。

use crate::db::{self, MarkedDaily};
use crate::domain::{Dream, DreamDetail, Memory, MemoryKind, MemoryMark, MemoryStatus, Tier};
use crate::error::{KivaiError, Result};
use rusqlite::Connection;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// 临时失败累计到这个次数就按类型降级/放弃。次数不多：每次处理都在用户一轮
/// 对话之后，5 次已经跨了好几轮，继续挂着只会让标记状态越来越难解释。
const MAX_ATTEMPTS: i64 = 5;

/// `add` 找最近邻时看多少条 active 深度记忆。和 ETL 的写入窗口同一个量级。
const MERGE_SCAN: usize = 600;

/// 同一时刻只跑一趟 flush。多轮对话可能几乎同时结束，让后来的那次直接走开：
/// 正在跑的那趟会把当时能看见的标记都处理掉，漏下的下一轮再来。
static FLUSHING: AtomicBool = AtomicBool::new(false);

/// 一趟 flush 的结果。给整理 digest 一句交代，也给 `dreams` 留账。
#[derive(Debug, Default, Clone)]
pub struct FlushSummary {
    /// 成功写入深度层的操作数（含删除）。
    pub applied: usize,
    /// 降级成普通日常的操作数。
    pub demoted: usize,
    /// 放弃的操作数（目前只有 delete）。
    pub dropped: usize,
    /// 被放弃删除的目标原文（已截断）。摘要里要能说出「哪条没删掉」，
    /// 不能只报一个数字——完整原因仍在 `dreams` 日志里。
    pub dropped_samples: Vec<String>,
    /// 临时失败、仍留在队列里的操作数。
    pub failed: usize,
}

impl FlushSummary {
    pub fn any(&self) -> bool {
        self.applied + self.demoted + self.dropped + self.failed > 0
    }

    pub fn note(&self) -> Option<String> {
        if !self.any() {
            return None;
        }
        let mut parts = Vec::new();
        if self.applied > 0 {
            parts.push(format!("{} 条深度操作已生效", self.applied));
        }
        if self.demoted > 0 {
            parts.push(format!(
                "{} 条因为目标已被改动或处理失败，降级成了普通日常（内容没丢）",
                self.demoted
            ));
        }
        if self.dropped > 0 {
            let samples: Vec<String> = self
                .dropped_samples
                .iter()
                .take(3)
                .map(|s| format!("「{}」", short(s)))
                .collect();
            let detail = if samples.is_empty() {
                String::new()
            } else {
                format!("，其中 {}", samples.join("、"))
            };
            parts.push(format!(
                "{} 条删除没能落地{}；目标原文还在，可能已被合并或改动，这次放弃",
                self.dropped, detail
            ));
        }
        if self.failed > 0 {
            parts.push(format!("{} 条临时失败，下次整理会重试", self.failed));
        }
        Some(parts.join("；"))
    }
}

/// 摘要里只放一小段原文，够用户认出是哪条就行；完整正文仍在梦境日志。
fn short(text: &str) -> String {
    const MAX: usize = 24;
    if text.chars().count() <= MAX {
        return text.to_string();
    }
    let mut s: String = text.chars().take(MAX).collect();
    s.push('…');
    s
}

struct FlushGuard;

impl FlushGuard {
    fn try_acquire() -> Option<Self> {
        FLUSHING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| FlushGuard)
    }

    /// 有别的 flush 在跑就等它结束，而不是直接走开。
    ///
    /// 直接走开会漏掉「这一轮刚插入、而前一趟在它插入之前就已经读完队列」的标记：
    /// 开关允许时这些标记要当场处理，不能指望下一轮补。前一趟最多处理几条，
    /// 等一会儿就好；30 秒还没轮上说明那条链卡住了，再等也只是陪跑。
    async fn acquire() -> Option<Self> {
        for _ in 0..300 {
            if let Some(g) = Self::try_acquire() {
                return Some(g);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        None
    }
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        FLUSHING.store(false, Ordering::Release);
    }
}

fn lock(db: &Arc<Mutex<Connection>>) -> Result<MutexGuard<'_, Connection>> {
    db.lock()
        .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))
}

/// 开关允许时立刻把队列处理一遍。总开关或做梦关着时什么都不做，标记原样留着；
/// 打开做梦后的那次 `spawn_if_enabled` 会接上。
pub async fn flush_marks(db: &Arc<Mutex<Connection>>, http: &reqwest::Client) -> Result<FlushSummary> {
    let allowed = {
        let conn = lock(db)?;
        super::enabled(&conn) && super::settings::dreaming_enabled(&conn)
    };
    if !allowed {
        return Ok(FlushSummary::default());
    }
    let _guard = match FlushGuard::acquire().await {
        Some(g) => g,
        None => return Ok(FlushSummary::default()),
    };
    // 排队等前一趟的时候开关可能被关掉（尤其是等满 30 秒那种）。关掉就是封存，
    // 这一趟不开始；已经开始的那一趟按用户的要求写完为止。
    {
        let conn = lock(db)?;
        if !(super::enabled(&conn) && super::settings::dreaming_enabled(&conn)) {
            return Ok(FlushSummary::default());
        }
    }

    let rows = {
        let conn = lock(db)?;
        db::list_marked_daily(&conn)?
    };
    if rows.is_empty() {
        return Ok(FlushSummary::default());
    }
    let rt = {
        let conn = lock(db)?;
        crate::embedding::resolve(&conn).ok().flatten()
    };

    // 晋升是 flush 之后的**独立一趟**：普通操作（包括这一轮刚写进去的 add /
    // update）先全部落定，promote 再按最终状态找要取代的 chunk、要替换的 fact。
    let (promote_rows, normal_rows): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|r| r.mark == MemoryMark::Promote);
    let normal_rows = in_processing_order(normal_rows);

    let mut summary = FlushSummary::default();
    let mut log = DreamDetail::default();
    let mut last_error: Option<String> = None;

    run_rows(
        db,
        http,
        rt.as_ref(),
        &normal_rows,
        &mut summary,
        &mut log,
        &mut last_error,
    )
    .await?;
    run_rows(
        db,
        http,
        rt.as_ref(),
        &promote_rows,
        &mut summary,
        &mut log,
        &mut last_error,
    )
    .await?;

    // 只有真干了点什么才记：空跑会让日志被一堆什么都没发生的记录填满。
    if summary.any() {
        let conn = lock(db)?;
        let dream = Dream {
            id: db::new_id(),
            run_at: db::now_ms(),
            phase: "flush".into(),
            detail: DreamDetail {
                added: log.added,
                dropped: log.dropped,
                ignored: log.ignored,
                error: last_error,
            },
        };
        db::record_dream(&conn, &dream)?;
    }
    Ok(summary)
}

/// 按给定顺序处理一批标记行，把结果并进同一份摘要和日志。
///
/// 两趟（普通操作、晋升）共用这一段：失败计数、到顶降级、放弃样本的规则必须
/// 完全一致，分开写迟早会分叉。
async fn run_rows(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: Option<&crate::embedding::Runtime>,
    rows: &[MarkedDaily],
    summary: &mut FlushSummary,
    log: &mut DreamDetail,
    last_error: &mut Option<String>,
) -> Result<()> {
    for row in rows {
        match process_one(db, http, rt, row).await {
            Ok(step) => {
                summary.applied += step.applied;
                summary.demoted += step.demoted;
                summary.dropped += step.dropped;
                if step.dropped > 0
                    && row.mark == MemoryMark::Delete
                    && let Some(t) = row.target_snapshot.as_deref().filter(|s| !s.trim().is_empty())
                {
                    summary.dropped_samples.push(t.to_string());
                }
                log.added.extend(step.log_added);
                log.dropped.extend(step.log_dropped);
                log.ignored.extend(step.log_ignored);
            }
            Err(e) => {
                let msg = e.to_string();
                *last_error = Some(msg.clone());
                let attempts = {
                    let conn = lock(db)?;
                    db::record_mark_failure(&conn, &row.memory.id, &msg)?
                };
                if attempts >= MAX_ATTEMPTS {
                    // 到顶了，这一条已经有结论（降级或放弃），不再算「还会重试」。
                    let fallback = fallback_after_failures(db, row)?;
                    summary.applied += fallback.applied;
                    summary.demoted += fallback.demoted;
                    summary.dropped += fallback.dropped;
                    if fallback.dropped > 0
                        && row.mark == MemoryMark::Delete
                        && let Some(t) =
                            row.target_snapshot.as_deref().filter(|s| !s.trim().is_empty())
                    {
                        summary.dropped_samples.push(t.to_string());
                    }
                    log.ignored.extend(fallback.log_ignored);
                } else {
                    summary.failed += 1;
                }
            }
        }
    }
    Ok(())
}

/// 启动/打开做梦时触发一次。失败只写进梦境日志，不打扰用户。
///
/// 但**最终放弃的删除**要另外写进 digest：这些时机没有当轮整理，而梦境日志在
/// 界面上看不见，用户会以为「让它忘掉」已经生效了。只追加 dropped 这一种终态，
/// 临时失败还会重试，不必每趟都刷一句。
pub async fn flush_and_report(db: &Arc<Mutex<Connection>>, http: &reqwest::Client) {
    match flush_marks(db, http).await {
        Ok(summary) if summary.dropped > 0 => {
            if let Some(note) = summary.note() {
                if let Ok(conn) = db.lock() {
                    if let Err(e) = db::append_digest_note(&conn, &note) {
                        eprintln!("[记忆标记] 放弃的删除写不进 digest：{e}");
                    }
                }
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("[记忆标记] 处理失败：{e}"),
    }
}

fn in_processing_order(mut rows: Vec<MarkedDaily>) -> Vec<MarkedDaily> {
    // `list_marked_daily` 已经按 mark_at 从早到晚；sort_by_key 是稳定排序，
    // 同一操作类型里仍然保持先来先处理。
    rows.sort_by_key(|r| match r.mark {
        MemoryMark::Delete => 0,
        MemoryMark::Update => 1,
        MemoryMark::Dedupe => 2,
        MemoryMark::Add => 3,
        // 实际不会走到：promote 在进这个函数之前就分到独立一趟了。
        MemoryMark::Promote => 4,
    });
    rows
}

#[derive(Default)]
struct Step {
    applied: usize,
    demoted: usize,
    dropped: usize,
    log_added: Vec<String>,
    log_dropped: Vec<String>,
    log_ignored: Vec<String>,
}

impl Step {
    fn applied(text: String) -> Self {
        Step {
            applied: 1,
            log_added: vec![text],
            ..Default::default()
        }
    }

    fn delete_applied(content: String) -> Self {
        Step {
            applied: 1,
            log_dropped: vec![content],
            ..Default::default()
        }
    }

    fn demoted(reason: String) -> Self {
        Step {
            demoted: 1,
            log_ignored: vec![reason],
            ..Default::default()
        }
    }

    fn dropped(reason: String) -> Self {
        Step {
            dropped: 1,
            log_ignored: vec![reason],
            ..Default::default()
        }
    }
}

async fn process_one(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: Option<&crate::embedding::Runtime>,
    row: &MarkedDaily,
) -> Result<Step> {
    match row.mark {
        MemoryMark::Delete => delete_op(db, row).await,
        MemoryMark::Update => update_op(db, http, rt, row).await,
        MemoryMark::Dedupe => dedupe_op(db, row).await,
        MemoryMark::Add => add_op(db, http, rt, row).await,
        MemoryMark::Promote => promote_op(db, http, rt, row).await,
    }
}

fn snapshot_matches(target: &Memory, row: &MarkedDaily) -> bool {
    row.target_snapshot.as_deref() == Some(target.content.as_str())
}

fn is_live_target(target: &Memory) -> bool {
    target.tier == Tier::Deep && target.status == MemoryStatus::Active
}

/// 在**同一个事务里**把模型指出的关联落成边。返回跳过的原因（给 `dreams`）。
///
/// 关联是辅助信息：目标被合并/删除/改动、或者已经连满，都只跳过这一条边，
/// **绝不回滚主操作**。所以这个函数不返回错误以外的副作用，调用方也不因它放弃
/// 已经写好的深度条目。
fn write_relations(
    conn: &Connection,
    owner: &str,
    row: &MarkedDaily,
) -> Result<Vec<String>> {
    write_relations_with(conn, owner, &row.relations)
}

/// [`write_relations`] 的正文。做梦晋升普通 `add` 行时也用这同一份判据：
/// 那两个来源（带标记的承运行、kind=fact 的日常行）只是入口不同，关联的校验
/// 规则必须完全一致。
pub(crate) fn write_relations_with(
    conn: &Connection,
    owner: &str,
    relations: &[crate::domain::RelationTarget],
) -> Result<Vec<String>> {
    let mut ignored = Vec::new();
    for rel in relations {
        if rel.id == owner {
            ignored.push("关联目标就是这次写入的条目，已跳过".to_string());
            continue;
        }
        let target = db::get_memory(conn, &rel.id)?.filter(is_live_target);
        let Some(target) = target else {
            ignored.push(format!(
                "关联目标 {} 已被合并、删除或不是 active 深度条目，已跳过",
                rel.id
            ));
            continue;
        };
        // 和 update/delete 的目标一样：抽取时的快照对不上，说明目标已经被改过。
        // 旧指令不能拿来越权建立一条模型没看见过的关联。
        if target.content != rel.snapshot {
            ignored.push(format!("关联目标 {} 在处理前被改动，已跳过", rel.id));
            continue;
        }
        if !db::insert_related(conn, owner, &rel.id)? {
            ignored.push(format!(
                "关联目标 {} 已经连满 {} 条关系，已跳过",
                rel.id, db::MAX_RELATIONS_PER_MEMORY
            ));
        }
    }
    Ok(ignored)
}

/// 读目标并核对快照。只有 deep + active + 正文一致才算可用。
fn load_target(db: &Arc<Mutex<Connection>>, row: &MarkedDaily) -> Result<Option<Memory>> {
    let Some(id) = row.target_id.as_deref() else {
        return Ok(None);
    };
    let conn = lock(db)?;
    let Some(target) = db::get_memory(&conn, id)? else {
        return Ok(None);
    };
    if is_live_target(&target) && snapshot_matches(&target, row) {
        Ok(Some(target))
    } else {
        Ok(None)
    }
}

/// 快照对不上时按操作类型处置。调用方必须**没有持有锁**。
fn on_mismatch(db: &Arc<Mutex<Connection>>, row: &MarkedDaily, why: &str) -> Result<Step> {
    let conn = lock(db)?;
    mismatch_with(&conn, row, why)
}

fn mismatch_with(conn: &Connection, row: &MarkedDaily, why: &str) -> Result<Step> {
    if row.mark == MemoryMark::Delete {
        // delete 的日常行只是承运标记：正文是从目标抄来的。这里如果只清标记，
        // 它会变成一条普通日常，之后又被 ETL 沉淀成 chunk——用户刚要求删掉的内容
        // 绕一圈自己回来了。所以放弃删除时必须把这条承运行一起清掉。
        db::purge_daily_row(conn, &row.memory.id)?;
        return Ok(Step::dropped(format!(
            "删除放弃：{why}（目标原文：{}）",
            row.target_snapshot.as_deref().unwrap_or("")
        )));
    }
    db::clear_daily_mark(conn, &row.memory.id)?;
    Ok(Step::demoted(format!(
        "{why}，已降级为普通日常（内容保留：{}）",
        row.memory.content
    )))
}

async fn delete_op(db: &Arc<Mutex<Connection>>, row: &MarkedDaily) -> Result<Step> {
    let Some(id) = row.target_id.clone() else {
        return on_mismatch(db, row, "删除没有目标 id");
    };
    if load_target(db, row)?.is_none() {
        return on_mismatch(db, row, "目标已被合并、改动或不存在");
    }

    let _write = super::deep_write_lock()?;
    let conn = lock(db)?;
    let tx = conn.unchecked_transaction()?;
    let still_there = db::get_memory(&tx, &id)?
        .filter(is_live_target)
        .filter(|t| snapshot_matches(t, row));
    let Some(target) = still_there else {
        drop(tx);
        return mismatch_with(&conn, row, "目标在处理前被改动");
    };

    // 硬删：没有回收站，用户明确选的。`delete_memories` 清向量和指向它的来源链接；
    // 别的条目里的 `superseded_by` 必须一起置空，不能指向一个不存在的 id。
    db::delete_memories(&tx, std::slice::from_ref(&id))?;
    db::clear_superseded_by(&tx, &id)?;
    db::purge_daily_row(&tx, &row.memory.id)?;
    tx.commit()?;
    Ok(Step::delete_applied(target.content))
}

async fn dedupe_op(db: &Arc<Mutex<Connection>>, row: &MarkedDaily) -> Result<Step> {
    let Some(id) = row.target_id.clone() else {
        return on_mismatch(db, row, "去重没有目标 id");
    };
    if load_target(db, row)?.is_none() {
        return on_mismatch(db, row, "目标已被合并、改动或不存在");
    }

    let _write = super::deep_write_lock()?;
    let conn = lock(db)?;
    let tx = conn.unchecked_transaction()?;
    let still_there = db::get_memory(&tx, &id)?
        .filter(is_live_target)
        .filter(|t| snapshot_matches(t, row));
    let Some(target) = still_there else {
        drop(tx);
        return mismatch_with(&conn, row, "目标在处理前被改动");
    };

    // 正文、kind、向量都不动：这是同一件事的新证据，只加支持度、推进时间。
    db::bump_deep_evidence(&tx, &id, target.support_count + 1, db::now_ms())?;
    db::set_memory_source(
        &tx,
        &id,
        row.memory.source_session_id.as_deref(),
        row.memory.source_message_id.as_deref(),
    )?;
    db::purge_daily_row(&tx, &row.memory.id)?;
    tx.commit()?;
    Ok(Step::applied(row.memory.content.clone()))
}

async fn update_op(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: Option<&crate::embedding::Runtime>,
    row: &MarkedDaily,
) -> Result<Step> {
    let Some(id) = row.target_id.clone() else {
        return on_mismatch(db, row, "更新没有目标 id");
    };
    if load_target(db, row)?.is_none() {
        return on_mismatch(db, row, "目标已被合并、改动或不存在");
    }
    let new_text = row.memory.content.trim();
    if new_text.is_empty() {
        // 空正文当普通日常留下没有意义（面板上是一条点不动的空气泡）。
        // 解析层已经挡过，这里是库被手工改过/旧版本残留时的兜底。
        let conn = lock(db)?;
        db::purge_daily_row(&conn, &row.memory.id)?;
        return Ok(Step::dropped("更新内容为空，标记和承运行已清掉".into()));
    }

    // 向量在锁外算。失败是临时错误：保留标记，下一次重试。
    let vector = match rt {
        Some(rt) => Some(embed_one(http, rt, new_text).await?),
        None => None,
    };

    let _write = super::deep_write_lock()?;
    let conn = lock(db)?;
    let tx = conn.unchecked_transaction()?;
    let current = db::get_memory(&tx, &id)?
        .filter(is_live_target)
        .filter(|t| snapshot_matches(t, row));
    let Some(current) = current else {
        drop(tx);
        return mismatch_with(&conn, row, "目标在处理前被改动");
    };

    if current.kind == MemoryKind::Fact {
        // B：fact 原地整条替换，id / 召回反馈 / 支持度都保留。
        db::update_deep_memory(&tx, &id, new_text, MemoryKind::Fact, current.support_count)?;
        write_vector(&tx, rt, &id, vector.as_deref())?;
        db::clear_links_for_deep(&tx, &id)?;
        db::set_memory_source(
            &tx,
            &id,
            row.memory.source_session_id.as_deref(),
            row.memory.source_message_id.as_deref(),
        )?;
        let ignored = write_relations(&tx, &id, row)?;
        db::purge_daily_row(&tx, &row.memory.id)?;
        tx.commit()?;
        let mut step = Step::applied(new_text.to_string());
        step.log_ignored.extend(ignored);
        Ok(step)
    } else {
        // C1：chunk 内容不能原地换掉（老来源链接指向的是旧文），新建一条，
        // 旧的标 superseded，宽限期后由维护硬删。
        let new = db::insert_deep_memory(
            &tx,
            new_text,
            MemoryKind::Chunk,
            row.memory.source_session_id.as_deref(),
            current.support_count + 1,
            row.memory.from_summary,
        )?;
        write_vector(&tx, rt, &new.id, vector.as_deref())?;
        db::set_memory_source(
            &tx,
            &new.id,
            row.memory.source_session_id.as_deref(),
            row.memory.source_message_id.as_deref(),
        )?;
        // 旧链接整体作废：它们记的是旧正文的来源，新正文和它们对不上。
        db::clear_links_for_deep(&tx, &id)?;
        // 关联边跟着走到新条目：旧条目要被取代，边留在这里等于指向历史。
        db::move_memory_relations(&tx, &id, &new.id)?;
        let ignored = write_relations(&tx, &new.id, row)?;
        db::set_memory_status(&tx, &id, MemoryStatus::Superseded, Some(&new.id))?;
        db::purge_daily_row(&tx, &row.memory.id)?;
        tx.commit()?;
        let mut step = Step::applied(new_text.to_string());
        step.log_ignored.extend(ignored);
        Ok(step)
    }
}

async fn add_op(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: Option<&crate::embedding::Runtime>,
    row: &MarkedDaily,
) -> Result<Step> {
    let text = row.memory.content.trim();
    if text.is_empty() {
        let conn = lock(db)?;
        db::purge_daily_row(&conn, &row.memory.id)?;
        return Ok(Step::dropped("新增内容为空，标记和承运行已清掉".into()));
    }

    // 向量先算：它有两条用途——写进新事实，或用来找最近邻。
    let vector = match rt {
        Some(rt) => Some(embed_one(http, rt, text).await?),
        None => None,
    };

    // 找同义条目。只有算出了向量、而且当前模型有足够近的邻居才合并；
    // 内置/云端模型阈值跟 ETL 共用 `embedding::cos_thresholds`。
    let merged = match (rt, vector.as_deref()) {
        (Some(rt), Some(v)) => find_merge_target(db, rt, v)?,
        _ => None,
    };

    let merged_text = merged.as_ref().map(|(target, _)| {
        super::dream::merge_text(&target.content, text, 200)
    });
    let merged_vector = match (rt, merged_text.as_deref()) {
        (Some(rt), Some(text)) => Some(embed_one(http, rt, text).await?),
        _ => None,
    };

    let _write = super::deep_write_lock()?;
    let conn = lock(db)?;
    let tx = conn.unchecked_transaction()?;

    let merged_into = match merged {
        Some((target, _)) => {
            // 处理前再对一次正文：中间被维护合并/别的操作改了，就不覆盖它，
            // 改为插入一条独立的新事实。宁可多一条，也不能把别人的改动盖掉。
            db::get_memory(&tx, &target.id)?
                .filter(is_live_target)
                .filter(|t| t.content == target.content)
                .map(|t| (t, merged_text.clone().unwrap_or_else(|| text.to_string())))
        }
        None => None,
    };

    match merged_into {
        Some((current, content)) => {
            // fact 优先：合并进任何条目都升级成 fact。
            let support = current.support_count + 1;
            db::update_deep_memory(&tx, &current.id, &content, MemoryKind::Fact, support)?;
            write_vector(&tx, rt, &current.id, merged_vector.as_deref())?;
            db::set_memory_source(
                &tx,
                &current.id,
                row.memory.source_session_id.as_deref(),
                row.memory.source_message_id.as_deref(),
            )?;
            // 合并进已有条目时，边挂在**幸存者**身上，不能挂在被删掉的承运行上。
            let ignored = write_relations(&tx, &current.id, row)?;
            db::purge_daily_row(&tx, &row.memory.id)?;
            tx.commit()?;
            let mut step = Step::applied(content);
            step.log_ignored.extend(ignored);
            Ok(step)
        }
        None => {
            let m = db::insert_deep_memory(
                &tx,
                text,
                MemoryKind::Fact,
                row.memory.source_session_id.as_deref(),
                1,
                row.memory.from_summary,
            )?;
            write_vector(&tx, rt, &m.id, vector.as_deref())?;
            db::set_memory_source(
                &tx,
                &m.id,
                row.memory.source_session_id.as_deref(),
                row.memory.source_message_id.as_deref(),
            )?;
            let ignored = write_relations(&tx, &m.id, row)?;
            db::purge_daily_row(&tx, &row.memory.id)?;
            tx.commit()?;
            let mut step = Step::applied(text.to_string());
            step.log_ignored.extend(ignored);
            Ok(step)
        }
    }
}

/// 把一条 chunk 晋升成 fact：写 fact、取代 chunk、搬关联，一个事务里完成。
///
/// 和 `update` 的区别是**目标的存在不是前提**。chunk 在抽取后被合并/改过，
/// 或者同槽位的 fact 被别的操作动过，都不该让这条用户信息消失：能用的目标就
/// 用，用不了就只落 fact，原因记进 `dreams`。真正失败（向量/库错）才留标记重试。
async fn promote_op(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: Option<&crate::embedding::Runtime>,
    row: &MarkedDaily,
) -> Result<Step> {
    let new_text = row.memory.content.trim();
    if new_text.is_empty() {
        let conn = lock(db)?;
        db::purge_daily_row(&conn, &row.memory.id)?;
        return Ok(Step::dropped("晋升内容为空，标记和承运行已清掉".into()));
    }

    // 向量在锁外算。失败是临时错误：保留标记，下一次重试。
    let vector = match rt {
        Some(rt) => Some(embed_one(http, rt, new_text).await?),
        None => None,
    };

    let _write = super::deep_write_lock()?;
    let conn = lock(db)?;
    let tx = conn.unchecked_transaction()?;
    let mut ignored = Vec::new();

    // 要取代的 chunk：还在、active、kind 仍是 chunk、正文没变。任何一条不满足
    // 都只是「它已经不是抽取时看见的那条了」，不取代，但 fact 照建。
    let chunk = match row.target_id.as_deref() {
        Some(id) => db::get_memory(&tx, id)?
            .filter(is_live_target)
            .filter(|m| m.kind == MemoryKind::Chunk)
            .filter(|m| snapshot_matches(m, row)),
        None => None,
    };
    if row.target_id.is_some() && chunk.is_none() {
        ignored.push(
            "要晋升的 chunk 已被合并、改动或不是 chunk，仍写入事实，但没有取代它".to_string(),
        );
    }

    // 同槽位的已有 fact：同样核对 kind 和快照。对不上就新建，绝不覆盖抽取后
    // 被别人改过的内容。
    let fact = match row.fact_target_id.as_deref() {
        Some(id) if row.target_id.as_deref() != Some(id) => db::get_memory(&tx, id)?
            .filter(is_live_target)
            .filter(|m| m.kind == MemoryKind::Fact)
            .filter(|m| row.fact_target_snapshot.as_deref() == Some(m.content.as_str())),
        _ => None,
    };
    if row.fact_target_id.is_some() && fact.is_none() {
        ignored.push("同槽位的已有事实已被改动或不存在，改为新建事实".to_string());
    }

    let fact_id = match fact {
        Some(current) if current.content.trim() == new_text => {
            // 说法一样：只加一次确认，正文和向量都不动。
            db::bump_deep_evidence(&tx, &current.id, current.support_count + 1, db::now_ms())?;
            db::set_memory_source(
                &tx,
                &current.id,
                row.memory.source_session_id.as_deref(),
                row.memory.source_message_id.as_deref(),
            )?;
            ignored.extend(write_relations(&tx, &current.id, row)?);
            current.id
        }
        Some(current) => {
            // 同一槽位换了值：原地替换，id / 召回反馈 / 支持度保留。
            db::update_deep_memory(
                &tx,
                &current.id,
                new_text,
                MemoryKind::Fact,
                current.support_count + 1,
            )?;
            write_vector(&tx, rt, &current.id, vector.as_deref())?;
            db::clear_links_for_deep(&tx, &current.id)?;
            db::set_memory_source(
                &tx,
                &current.id,
                row.memory.source_session_id.as_deref(),
                row.memory.source_message_id.as_deref(),
            )?;
            ignored.extend(write_relations(&tx, &current.id, row)?);
            current.id
        }
        None => {
            let m = db::insert_deep_memory(
                &tx,
                new_text,
                MemoryKind::Fact,
                row.memory.source_session_id.as_deref(),
                1,
                row.memory.from_summary,
            )?;
            write_vector(&tx, rt, &m.id, vector.as_deref())?;
            db::set_memory_source(
                &tx,
                &m.id,
                row.memory.source_session_id.as_deref(),
                row.memory.source_message_id.as_deref(),
            )?;
            ignored.extend(write_relations(&tx, &m.id, row)?);
            m.id
        }
    };

    if let Some(chunk) = chunk {
        // 取代而不是硬删：旧 chunk 的正文、来源链接和 superseded_by 都留着，
        // 维护宽限期后才真正删掉。用户信息换了说法，旧说法仍可追溯。
        db::set_memory_status(&tx, &chunk.id, MemoryStatus::Superseded, Some(&fact_id))?;
        // 关联边跟着走到 fact：chunk 被取代后，边留在历史条目上等于丢了。
        db::move_memory_relations(&tx, &chunk.id, &fact_id)?;
        // 旧链接指向的是旧正文，fact 已经换了说法，留着只会让更正传播拿旧文
        // 去改新正文。和 update 的 chunk 分支同一处理。
        db::clear_links_for_deep(&tx, &chunk.id)?;
    }

    db::purge_daily_row(&tx, &row.memory.id)?;
    tx.commit()?;
    let mut step = Step::applied(new_text.to_string());
    step.log_ignored.extend(ignored);
    Ok(step)
}

/// 只在这一趟失败次数到顶时调用。按操作类型收拾残局，**内容永远不丢**。
fn fallback_after_failures(db: &Arc<Mutex<Connection>>, row: &MarkedDaily) -> Result<Step> {
    let conn = lock(db)?;
    let total = row.attempts + 1;
    let why = row.last_error.as_deref().unwrap_or("未记录原因");
    if row.mark == MemoryMark::Delete {
        // 同 `mismatch_with`：delete 的日常行走不到深度层，就该整条消失；
        // 退回普通日常等于把用户要删的内容换个层级留住。
        db::purge_daily_row(&conn, &row.memory.id)?;
        return Ok(Step::dropped(format!(
            "删除连续失败 {total} 次，已放弃（目标原文：{}；最后一次错误：{why}）",
            row.target_snapshot.as_deref().unwrap_or("")
        )));
    }
    if row.mark == MemoryMark::Promote {
        // 晋升失败：承运行改成普通日常 **fact**，等做梦 ETL 再晋升；旧 chunk
        // 保持不动。宁可暂时和 chunk 重复，也不能把用户信息退回 chunk 后按
        // 时间清掉。`mark_relations` 保留，ETL 晋升时照常核对快照补边。
        db::demote_promote_to_fact(&conn, &row.memory.id)?;
        return Ok(Step::demoted(format!(
            "晋升连续失败 {total} 次，已改成普通日常事实，等做梦再晋升：{}（最后一次错误：{why}）",
            row.memory.content
        )));
    }
    db::clear_daily_mark(&conn, &row.memory.id)?;
    Ok(match row.mark {
        MemoryMark::Add => Step::demoted(format!(
            "新增连续失败 {total} 次，已退回普通日常：{}（最后一次错误：{why}）",
            row.memory.content
        )),
        _ => Step::demoted(format!(
            "操作连续失败 {total} 次，已退回普通日常：{}（最后一次错误：{why}）",
            row.memory.content
        )),
    })
}

async fn embed_one(
    http: &reqwest::Client,
    rt: &crate::embedding::Runtime,
    text: &str,
) -> Result<Vec<f32>> {
    let mut v =
        crate::embedding::embed_batch(http, rt, &[text.to_string()]).await?;
    v.pop()
        .ok_or_else(|| KivaiError::Msg("embedding 没有返回向量".into()))
}

/// 在 active 深度记忆里找和这条新事实最像的一条。只在这个窗口里找，
/// 全库两两比较的代价不值得——新条目之间的重复 ETL 写入时已经挡过一轮。
fn find_merge_target(
    db: &Arc<Mutex<Connection>>,
    rt: &crate::embedding::Runtime,
    vector: &[f32],
) -> Result<Option<(Memory, f32)>> {
    let (_, merge_cos) = crate::embedding::cos_thresholds(&rt.model_key());
    let conn = lock(db)?;
    // 升级前就存在的那几条老深度记忆，用户明确要求正文/时间都不动。模型显式
    // update/delete 它们仍然放行（那是用户的指令），但 `add` 找近邻时不能顺手
    // 把它们改掉。
    let upgrade_at = db::get_meta(&conn, db::MEMORY_UPGRADE_KEY)?
        .and_then(|s| s.parse::<i64>().ok());
    let candidates = db::list_deep_for_maintenance(&conn, MERGE_SCAN)?;
    let ids: Vec<String> = candidates.iter().map(|m| m.id.clone()).collect();
    let mut vectors: std::collections::HashMap<String, Vec<f32>> =
        db::vectors_for_ids(&conn, &rt.model_key(), &ids)?
            .into_iter()
            .collect();

    let mut best: Option<(Memory, f32)> = None;
    for m in candidates {
        if m.embedding_stale {
            continue;
        }
        if upgrade_at.is_some_and(|up| m.created_at < up) {
            continue;
        }
        let Some(v) = vectors.remove(&m.id) else {
            continue;
        };
        if v.len() != vector.len() {
            continue;
        }
        let cos = crate::embedding::cosine(vector, &v);
        if cos < merge_cos {
            continue;
        }
        if best.as_ref().map_or(true, |(_, b)| cos > *b) {
            best = Some((m, cos));
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MemoryKind;
    use std::path::PathBuf;

    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            Self(std::env::temp_dir().join(format!("kivai-flush-{tag}-{}.db", db::new_id())))
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    async fn setup(
        tag: &str,
    ) -> (
        TempDb,
        Arc<Mutex<Connection>>,
        reqwest::Client,
        crate::embedding::builtin::ForceUnavailable,
    ) {
        let tmp = TempDb::new(tag);
        let conn = db::open(tmp.path()).unwrap();
        super::super::settings::set_enabled(&conn, true).unwrap();
        super::super::settings::set_dreaming_enabled(&conn, true).unwrap();
        // 测试机上内置模型文件通常是齐的，不强制关掉的话 `resolve` 会返回
        // Some，flush 真的跑本地推理。这里要的是「没有可用 embedding」那条路。
        let forced = crate::embedding::builtin::force_unavailable();
        (
            tmp,
            Arc::new(Mutex::new(conn)),
            reqwest::Client::new(),
            forced,
        )
    }

    fn deep_fact(conn: &Connection, content: &str, support: i64) -> Memory {
        db::insert_deep_memory(conn, content, MemoryKind::Fact, None, support, false).unwrap()
    }

    fn deep_chunk(conn: &Connection, content: &str) -> Memory {
        db::insert_deep_memory(conn, content, MemoryKind::Chunk, None, 1, false).unwrap()
    }

    fn marked(
        conn: &Connection,
        content: &str,
        mark: MemoryMark,
        target: Option<(&str, &str)>,
    ) -> Memory {
        let (id, snapshot) = match target {
            Some((id, text)) => (Some(id), Some(text)),
            None => (None, None),
        };
        let m = db::insert_marked_daily(
            conn,
            content,
            Some("s1"),
            false,
            mark,
            id,
            snapshot,
            None,
            &[],
        )
        .unwrap();
        db::set_memory_source_message(conn, &m.id, Some("m1")).unwrap();
        m
    }

    fn promote_row(
        conn: &Connection,
        content: &str,
        target: (&str, &str),
        fact_target: Option<(&str, &str)>,
    ) -> Memory {
        let m = db::insert_marked_daily(
            conn,
            content,
            Some("s1"),
            false,
            MemoryMark::Promote,
            Some(target.0),
            Some(target.1),
            fact_target,
            &[],
        )
        .unwrap();
        db::set_memory_source_message(conn, &m.id, Some("m1")).unwrap();
        m
    }

    /// 四种操作各走一遍：深度层该变的变了、该没的没了，承运行全部清掉。
    #[tokio::test]
    async fn applies_every_operation_and_purges_carrier_rows() {
        let (_tmp, db, http, _forced) = setup("all-ops").await;

        let fact_update = {
            let conn = db.lock().unwrap();
            deep_fact(&conn, "用户住杭州", 1)
        };
        let fact_dedupe = {
            let conn = db.lock().unwrap();
            deep_fact(&conn, "用户主力语言是 Rust", 1)
        };
        let chunk_update = {
            let conn = db.lock().unwrap();
            deep_chunk(&conn, "关于 Kivai 项目的聊天")
        };
        let chunk_delete = {
            let conn = db.lock().unwrap();
            deep_chunk(&conn, "用户临时提过的一个话题")
        };

        let (add_row, update_fact_row, update_chunk_row, dedupe_row, delete_row) = {
            let conn = db.lock().unwrap();
            // 旧链接：update 后必须清掉，delete 的那条也不该留着。
            db::insert_memory_link(&conn, &fact_update.id, "old-daily", "用户住杭州").unwrap();
            db::insert_memory_link(
                &conn,
                &chunk_update.id,
                "old-daily-2",
                "关于 Kivai 项目的聊天",
            )
            .unwrap();
            // 一条指向待删 chunk 的 superseded_by：删完必须置空。
            db::set_memory_status(
                &conn,
                &fact_dedupe.id,
                MemoryStatus::Active,
                Some(&chunk_delete.id),
            )
            .unwrap();

            (
                marked(&conn, "用户主力语言是 Rust 和 Tauri", MemoryMark::Add, None),
                marked(
                    &conn,
                    "用户现居上海",
                    MemoryMark::Update,
                    Some((&fact_update.id, "用户住杭州")),
                ),
                marked(
                    &conn,
                    "关于 Kivai 项目的长期聊天",
                    MemoryMark::Update,
                    Some((&chunk_update.id, "关于 Kivai 项目的聊天")),
                ),
                marked(
                    &conn,
                    "用户主力语言是 Rust",
                    MemoryMark::Dedupe,
                    Some((&fact_dedupe.id, "用户主力语言是 Rust")),
                ),
                marked(
                    &conn,
                    "用户临时提过的一个话题",
                    MemoryMark::Delete,
                    Some((&chunk_delete.id, "用户临时提过的一个话题")),
                ),
            )
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 5, "{summary:?}");
        assert_eq!(summary.demoted, 0, "{summary:?}");
        assert_eq!(summary.dropped, 0, "{summary:?}");
        assert_eq!(summary.failed, 0, "{summary:?}");

        let conn = db.lock().unwrap();

        // add：新事实，来源指针从日常行抄过来，没向量所以标 stale。
        let added = db::list_deep_memories(&conn, true)
            .unwrap()
            .into_iter()
            .find(|m| m.content == "用户主力语言是 Rust 和 Tauri")
            .expect("add 应该产生一条 fact");
        assert_eq!(added.kind, MemoryKind::Fact);
        assert_eq!(added.source_session_id.as_deref(), Some("s1"));
        assert_eq!(added.source_message_id.as_deref(), Some("m1"));
        assert!(added.embedding_stale);

        // update fact：正文原地换掉，支持度保留。
        let fact = db::get_memory(&conn, &fact_update.id).unwrap().unwrap();
        assert_eq!(fact.content, "用户现居上海");
        assert_eq!(fact.support_count, 1);
        assert_eq!(fact.source_message_id.as_deref(), Some("m1"));

        // update chunk：旧条目 superseded，新条目 active 且内容是新的。
        let old_chunk = db::get_memory(&conn, &chunk_update.id).unwrap().unwrap();
        assert_eq!(old_chunk.status, MemoryStatus::Superseded);
        let new_chunk_id = old_chunk.superseded_by.expect("必须指向新条目");
        let new_chunk = db::get_memory(&conn, &new_chunk_id).unwrap().unwrap();
        assert_eq!(new_chunk.content, "关于 Kivai 项目的长期聊天");
        assert_eq!(new_chunk.kind, MemoryKind::Chunk);
        assert_eq!(new_chunk.support_count, 2);

        // dedupe：正文一个字不动，支持度 +1。
        let deduped = db::get_memory(&conn, &fact_dedupe.id).unwrap().unwrap();
        assert_eq!(deduped.content, "用户主力语言是 Rust");
        assert_eq!(deduped.support_count, 2);
        assert!(deduped.superseded_by.is_none(), "被删目标留下的指针要置空");

        // delete：硬删。
        assert!(db::get_memory(&conn, &chunk_delete.id).unwrap().is_none());

        // 所有承运行都没了，旧链接也清了。
        for row in [&add_row, &update_fact_row, &update_chunk_row, &dedupe_row, &delete_row] {
            assert!(
                db::get_memory(&conn, &row.id).unwrap().is_none(),
                "承运行应该被整条删掉"
            );
        }
        let links: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);

        // 梦境日志有这一笔，没有就事后查不到谁删了什么。
        let phase: String = conn
            .query_row(
                "SELECT phase FROM dreams ORDER BY run_at DESC, rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase, "flush");
    }

    /// 快照对不上：update 降级成普通日常（内容保留），delete 放弃并把承运行清掉。
    /// 两种都不许碰已经变过的目标。
    #[tokio::test]
    async fn snapshot_mismatch_never_overwrites_the_target() {
        let (_tmp, db, http, _forced) = setup("mismatch").await;

        let (fact, update_row, delete_row, delete_target) = {
            let conn = db.lock().unwrap();
            let fact = deep_fact(&conn, "用户住杭州", 1);
            let delete_target = deep_chunk(&conn, "要被删掉的话题");
            // 抽取之后、处理之前，目标被别人改了。
            db::update_deep_memory(
                &conn,
                &fact.id,
                "用户现居上海（维护改过）",
                MemoryKind::Fact,
                1,
            )
            .unwrap();
            let update_row = marked(
                &conn,
                "用户住北京",
                MemoryMark::Update,
                Some((&fact.id, "用户住杭州")),
            );
            let delete_row = marked(
                &conn,
                "要被删掉的话题",
                MemoryMark::Delete,
                Some((&delete_target.id, "要被删掉的话题")),
            );
            (fact, update_row, delete_row, delete_target)
        };
        // 删除目标在抽取后消失。
        {
            let conn = db.lock().unwrap();
            db::delete_memories(&conn, &[delete_target.id.clone()]).unwrap();
        }

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 0, "{summary:?}");
        assert_eq!(summary.demoted, 1, "{summary:?}");
        assert_eq!(summary.dropped, 1, "{summary:?}");
        assert_eq!(summary.failed, 0, "{summary:?}");

        let conn = db.lock().unwrap();
        let untouched = db::get_memory(&conn, &fact.id).unwrap().unwrap();
        assert_eq!(untouched.content, "用户现居上海（维护改过）");

        // update 的承运行退回普通日常，正文没丢，标记已清。
        let demoted = db::get_memory(&conn, &update_row.id).unwrap().unwrap();
        assert_eq!(demoted.content, "用户住北京");
        let mark: Option<String> = conn
            .query_row(
                "SELECT mark FROM memories WHERE id = ?1",
                [&update_row.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(mark.is_none());

        // delete 的承运行是抄来的目标正文，放弃时必须整条消失，否则会绕回来。
        assert!(db::get_memory(&conn, &delete_row.id).unwrap().is_none());
    }

    /// promote 没有同槽位事实：新建 fact、旧 chunk 标 superseded、关联边改挂。
    #[tokio::test]
    async fn promote_creates_a_fact_and_supersedes_the_chunk() {
        let (_tmp, db, http, _forced) = setup("promote-new").await;
        let (chunk, other, row) = {
            let conn = db.lock().unwrap();
            let chunk = deep_chunk(&conn, "用户住在杭州（聊天里提过）");
            let other = deep_fact(&conn, "用户主力语言是 Rust", 1);
            db::insert_related(&conn, &chunk.id, &other.id).unwrap();
            let row = promote_row(
                &conn,
                "用户现居上海",
                (&chunk.id, "用户住在杭州（聊天里提过）"),
                None,
            );
            (chunk, other, row)
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 1, "{summary:?}");
        assert_eq!(summary.demoted, 0, "{summary:?}");
        assert_eq!(summary.failed, 0, "{summary:?}");

        let conn = db.lock().unwrap();
        let old = db::get_memory(&conn, &chunk.id).unwrap().unwrap();
        assert_eq!(old.status, MemoryStatus::Superseded);
        let fact_id = old.superseded_by.clone().expect("旧 chunk 要指向新 fact");
        let fact = db::get_memory(&conn, &fact_id).unwrap().unwrap();
        assert_eq!(fact.content, "用户现居上海");
        assert_eq!(fact.kind, MemoryKind::Fact);
        assert_eq!(fact.tier, Tier::Deep);
        assert_eq!(fact.support_count, 1);
        assert_eq!(fact.source_session_id.as_deref(), Some("s1"));
        assert_eq!(fact.source_message_id.as_deref(), Some("m1"));
        assert!(fact.embedding_stale, "没有 embedding 时要标 stale 等维护补");

        let neighbors = db::related_memories(&conn, &[other.id.clone()]).unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].id, fact_id, "关联边要跟着走到 fact");
        assert!(
            db::get_memory(&conn, &row.id).unwrap().is_none(),
            "承运行要清掉"
        );
    }

    /// 同槽位已有 fact：原地替换，id / 支持度保留，chunk 照样被取代。
    #[tokio::test]
    async fn promote_replaces_the_existing_fact_in_the_same_slot() {
        let (_tmp, db, http, _forced) = setup("promote-replace").await;
        let (chunk, fact, row) = {
            let conn = db.lock().unwrap();
            let chunk = deep_chunk(&conn, "用户住在杭州（聊天里提过）");
            let fact = deep_fact(&conn, "用户现居杭州", 1);
            let row = promote_row(
                &conn,
                "用户现居上海",
                (&chunk.id, "用户住在杭州（聊天里提过）"),
                Some((&fact.id, "用户现居杭州")),
            );
            (chunk, fact, row)
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 1, "{summary:?}");

        let conn = db.lock().unwrap();
        let updated = db::get_memory(&conn, &fact.id).unwrap().unwrap();
        assert_eq!(updated.content, "用户现居上海", "原地替换，不新建");
        assert_eq!(updated.kind, MemoryKind::Fact);
        assert_eq!(updated.support_count, 2);
        assert_eq!(updated.source_message_id.as_deref(), Some("m1"));
        let old = db::get_memory(&conn, &chunk.id).unwrap().unwrap();
        assert_eq!(old.status, MemoryStatus::Superseded);
        assert_eq!(old.superseded_by.as_deref(), Some(fact.id.as_str()));
        assert!(db::get_memory(&conn, &row.id).unwrap().is_none());
    }

    /// 说法和已有 fact 一模一样：只加一次确认，正文不动，chunk 照样取代。
    #[tokio::test]
    async fn promote_with_an_identical_fact_dedupes_it() {
        let (_tmp, db, http, _forced) = setup("promote-dedupe").await;
        let (chunk, fact, _row) = {
            let conn = db.lock().unwrap();
            let chunk = deep_chunk(&conn, "用户现居杭州（聊天里提过）");
            let fact = deep_fact(&conn, "用户现居杭州", 1);
            let row = promote_row(
                &conn,
                "用户现居杭州",
                (&chunk.id, "用户现居杭州（聊天里提过）"),
                Some((&fact.id, "用户现居杭州")),
            );
            (chunk, fact, row)
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 1, "{summary:?}");

        let conn = db.lock().unwrap();
        let deduped = db::get_memory(&conn, &fact.id).unwrap().unwrap();
        assert_eq!(deduped.content, "用户现居杭州");
        assert_eq!(deduped.support_count, 2);
        let old = db::get_memory(&conn, &chunk.id).unwrap().unwrap();
        assert_eq!(old.status, MemoryStatus::Superseded);
        assert_eq!(old.superseded_by.as_deref(), Some(fact.id.as_str()));
    }

    /// 要取代的 chunk 在抽取后被改过：事实照建，但不许取代一条模型没看见的
    /// 新正文。宁可暂时重复，也不丢用户信息。
    #[tokio::test]
    async fn promote_survives_a_stale_chunk_target() {
        let (_tmp, db, http, _forced) = setup("promote-stale-chunk").await;
        let (chunk, row) = {
            let conn = db.lock().unwrap();
            let chunk = deep_chunk(&conn, "用户住在杭州（聊天里提过）");
            let row = promote_row(
                &conn,
                "用户现居上海",
                (&chunk.id, "用户住在杭州（聊天里提过）"),
                None,
            );
            // 抽取之后、处理之前，chunk 被维护改过。
            db::update_deep_memory(&conn, &chunk.id, "用户住在杭州（改过）", MemoryKind::Chunk, 1)
                .unwrap();
            (chunk, row)
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 1, "{summary:?}");
        assert_eq!(summary.demoted, 0, "{summary:?}");

        let conn = db.lock().unwrap();
        let fact = db::list_deep_memories(&conn, true)
            .unwrap()
            .into_iter()
            .find(|m| m.content == "用户现居上海")
            .expect("事实必须照建");
        assert_eq!(fact.kind, MemoryKind::Fact);
        let untouched = db::get_memory(&conn, &chunk.id).unwrap().unwrap();
        assert_eq!(untouched.status, MemoryStatus::Active, "被改过的 chunk 不许取代");
        assert_eq!(untouched.content, "用户住在杭州（改过）");
        assert!(untouched.superseded_by.is_none());
        assert!(db::get_memory(&conn, &row.id).unwrap().is_none());
    }

    /// 同槽位 fact 在抽取后被改过：不改它，另建一条新 fact；旧 chunk 照常取代。
    #[tokio::test]
    async fn promote_with_a_stale_fact_target_creates_a_new_fact() {
        let (_tmp, db, http, _forced) = setup("promote-stale-fact").await;
        let (chunk, fact, _row) = {
            let conn = db.lock().unwrap();
            let chunk = deep_chunk(&conn, "用户住在杭州（聊天里提过）");
            let fact = deep_fact(&conn, "用户现居杭州", 1);
            let row = promote_row(
                &conn,
                "用户现居上海",
                (&chunk.id, "用户住在杭州（聊天里提过）"),
                Some((&fact.id, "用户现居杭州")),
            );
            db::update_deep_memory(&conn, &fact.id, "用户现居南京（改过）", MemoryKind::Fact, 1)
                .unwrap();
            (chunk, fact, row)
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 1, "{summary:?}");

        let conn = db.lock().unwrap();
        let touched = db::get_memory(&conn, &fact.id).unwrap().unwrap();
        assert_eq!(touched.content, "用户现居南京（改过）", "旧 fact 不许覆盖");
        let new_fact = db::list_deep_memories(&conn, true)
            .unwrap()
            .into_iter()
            .find(|m| m.content == "用户现居上海")
            .expect("快照对不上就新建");
        let old = db::get_memory(&conn, &chunk.id).unwrap().unwrap();
        assert_eq!(old.status, MemoryStatus::Superseded);
        assert_eq!(old.superseded_by.as_deref(), Some(new_fact.id.as_str()));
    }

    /// 晋升连续失败到顶：承运行改成普通日常 **fact**（不是 chunk），旧 chunk
    /// 保持不动。用户信息不能被降成会按时间清掉的 chunk。
    #[tokio::test]
    async fn promote_fallback_keeps_the_text_as_a_daily_fact() {
        let (_tmp, db, _http, _forced) = setup("promote-fallback").await;
        let (chunk, row) = {
            let conn = db.lock().unwrap();
            let chunk = deep_chunk(&conn, "用户住在杭州（聊天里提过）");
            let other = deep_fact(&conn, "用户主力语言是 Rust", 1);
            let row = db::insert_marked_daily(
                &conn,
                "用户现居上海",
                Some("s1"),
                false,
                MemoryMark::Promote,
                Some(&chunk.id),
                Some("用户住在杭州（聊天里提过）"),
                None,
                &[crate::domain::RelationTarget {
                    id: other.id.clone(),
                    snapshot: other.content.clone(),
                }],
            )
            .unwrap();
            (chunk, row)
        };
        let queued = {
            let conn = db.lock().unwrap();
            db::list_marked_daily(&conn).unwrap()
        };
        assert_eq!(queued.len(), 1);

        let step = fallback_after_failures(&db, &queued[0]).unwrap();
        assert_eq!(step.demoted, 1);

        let conn = db.lock().unwrap();
        let carrier = db::get_memory(&conn, &row.id).unwrap().unwrap();
        assert_eq!(carrier.tier, Tier::Daily);
        assert_eq!(carrier.kind, MemoryKind::Fact, "要留给 ETL 按事实晋升");
        assert_eq!(carrier.content, "用户现居上海");
        let mark: Option<String> = conn
            .query_row(
                "SELECT mark FROM memories WHERE id = ?1",
                [&row.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(mark.is_none(), "标记要清掉，否则 ETL 永远不会看它");
        let relations: Option<String> = conn
            .query_row(
                "SELECT mark_relations FROM memories WHERE id = ?1",
                [&row.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(relations.is_some(), "关联目标要留给 ETL 补边");
        let untouched = db::get_memory(&conn, &chunk.id).unwrap().unwrap();
        assert_eq!(untouched.status, MemoryStatus::Active);
    }

    /// 关联和深度写入同一个事务：有效目标落边，处理前被改过的目标只跳边、
    /// 不影响 add 本身。
    #[tokio::test]
    async fn add_writes_relations_and_skips_changed_targets() {
        let (_tmp, db, http, _forced) = setup("relations").await;
        let (valid, stale, row) = {
            let conn = db.lock().unwrap();
            let valid = deep_fact(&conn, "用户主力语言是 Rust", 1);
            let stale = deep_fact(&conn, "用户住杭州", 1);
            let row = db::insert_marked_daily(
                &conn,
                "用户用 Tauri 做 Kivai 桌面端",
                Some("s1"),
                false,
                MemoryMark::Add,
                None,
                None,
                None,
                &[
                    crate::domain::RelationTarget {
                        id: valid.id.clone(),
                        snapshot: valid.content.clone(),
                    },
                    crate::domain::RelationTarget {
                        id: stale.id.clone(),
                        snapshot: stale.content.clone(),
                    },
                ],
            )
            .unwrap();
            // 抽取之后目标被改：这条边必须跳过。
            db::update_deep_memory(&conn, &stale.id, "用户现居上海", MemoryKind::Fact, 1)
                .unwrap();
            (valid, stale, row)
        };

        let summary = flush_marks(&db, &http).await.unwrap();
        assert_eq!(summary.applied, 1, "{summary:?}");
        assert_eq!(summary.failed, 0, "{summary:?}");

        let conn = db.lock().unwrap();
        let added = db::list_deep_memories(&conn, true)
            .unwrap()
            .into_iter()
            .find(|m| m.content == "用户用 Tauri 做 Kivai 桌面端")
            .expect("add 要照常落成 fact");
        let neighbors = db::related_memories(&conn, &[valid.id.clone()]).unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].id, added.id);
        assert!(
            db::related_memories(&conn, &[stale.id.clone()]).unwrap().is_empty(),
            "快照对不上的边不许建"
        );
        // 承运行照样清掉。
        assert!(db::get_memory(&conn, &row.id).unwrap().is_none());
    }

    /// 被放弃的删除要在摘要里说出「哪条没删掉」，不能只剩一个数字；
    /// 原文过长时截断，最多列三条。
    #[test]
    fn note_names_dropped_delete_targets() {
        // 26 个字，超过 24 字的截断线。
        let long = "这是一条特别特别长的目标原文用来验证截断行为是否正确";
        let summary = FlushSummary {
            dropped: 4,
            dropped_samples: vec![
                long.into(),
                "杭州".into(),
                "上海".into(),
                "南京".into(),
            ],
            ..Default::default()
        };
        let note = summary.note().unwrap();
        assert!(note.contains("4 条删除没能落地"), "{note}");
        assert!(note.contains("目标原文还在"), "{note}");

        let truncated = format!("「{}…」", long.chars().take(24).collect::<String>());
        assert!(note.contains(&truncated), "{note}");
        assert!(!note.contains(long), "长原文不该整段进摘要：{note}");

        // 最多三条：长原文、杭州、上海入选，南京不出现。
        assert!(note.contains("、「杭州」、「上海」"), "{note}");
        assert!(!note.contains("南京"), "{note}");
    }

    /// 只有计数、没拿到样本时（例如目标快照是空的）也不能凭空生成引号。
    #[test]
    fn note_without_dropped_samples_stays_plain() {
        let summary = FlushSummary {
            dropped: 1,
            ..Default::default()
        };
        let note = summary.note().unwrap();
        assert!(note.contains("1 条删除没能落地；目标原文还在"), "{note}");
        assert!(!note.contains("，其中"), "{note}");
    }
}

/// 写向量；没有可用 embedding 时把条目标成 stale，等维护补算。
fn write_vector(
    conn: &Connection,
    rt: Option<&crate::embedding::Runtime>,
    id: &str,
    vector: Option<&[f32]>,
) -> Result<()> {
    match (rt, vector) {
        (Some(rt), Some(v)) => {
            db::upsert_vector(conn, id, &rt.model_key(), v, v.len() as u32)
        }
        _ => db::set_embedding_stale(conn, id, true),
    }
}
