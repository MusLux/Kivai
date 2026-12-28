//! 梦境：**日常记忆 → 深度记忆的向量 ETL**，加上对深度记忆自身的确定性维护。
//!
//! 沉淀与维护全部使用确定性算法，不让小模型参与打分：小模型给分不稳定，而且
//! 每次给的分还不一样，同一个库跑两次会得到两套结论。这里坚持一条原则：
//!
//! > **判断是算出来的，不交给模型。**
//!
//! ## 一条链
//!
//! 1. **ETL**（[`etl_once`]）：未处理的日常记忆先算 embedding，再并查集聚簇。
//!    簇一律沉淀成 `chunk`；和已有深度条目余弦够近就并进去（**fact 优先**：并进
//!    fact 的仍是 fact），否则新建。写入、挂来源链接、标记日常已处理在同一个
//!    事务里。`fact` 不由这条链产生——它只来自模型对日常记忆打的 `add`，
//!    见 [`super::flush`]。
//! 2. **更正传播**（[`propagate_corrections`]）：用户改过的日常记忆把新说法写回
//!    它连着的深度条目。有来源快照就原地**替换**，否则按来源重建；老链接没有
//!    快照时 supersede 旧条目、新建一条。绝不能退化成追加——那会让新旧说法
//!    永久共存。
//! 3. **维护**（[`maintenance_once`]）：近邻去重合并、到期 chunk 归档、过期条目
//!    硬删、stale 向量补算。合并/归档/删除不可逆，全部写进 `dreams` 日志。
//!
//! 判断全部是确定性的；embedding 是唯一的外部依赖（内置模型随安装包分发）。
//!
//! ## 锁纪律
//!
//! **持有 `Connection` 时不 `.await`**。要等网络的地方先算好结果，再拿锁一个
//! 事务写完——半途失败时下一次从完整状态重来，不会把支持度重复累加。
//!
//! ## 唯一会被改的一层
//!
//! 原则：「梦境记忆只对长期记忆进行修改，与日常记忆无关」。日常那层只被标记
//! 「已处理」（`promoted_at`），内容不删不改；合并、归档只发生在深度层。
//!
//! ## 不留保险
//!
//! 维护阶段的改动直接生效、不可逆。替代保障是 [`crate::db::record_dream`] 写下的
//! `dreams` 日志：记下淘汰/归档了哪些、原文是什么。**「看得见」和「能回退」是
//! 两回事**，这里只买前者。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::domain::{Dream, DreamDetail, Memory, MemoryKind, MemoryStatus};
use crate::error::{KivaiError, Result};
use crate::{db, embedding};

/// 未处理的**普通日常记忆**（`mark IS NULL`）达到这个数才做常规 ETL。
///
/// 2026-11-06 用户拍板的判据：不再按固定时间间隔做梦，而是「攒够 30 条」再跑。
/// 带操作标记的承运行不在这里计数——它们走 [`super::flush`]，每轮整理后立即处理，
/// 不等 30 条。另外三条例外（更正、队列没清完、保留期到期）见 [`dream_if_due`]。
const PENDING_TRIGGER: usize = 30;

/// 一次做梦最多处理多少条日常记忆。和批大小对齐，30 条能一次清空；
/// 存量回填也按这个批大小慢慢消化。
const MAX_ETL: usize = 50;

/// 两次**尝试**之间至少隔 30 分钟。用户更正可以绕过。
const DEBOUNCE_MINUTES: i64 = 30;

/// 失败后的退避：5 → 15 → 60 分钟。成功清零。
const BACKOFF_MINUTES: [i64; 3] = [5, 15, 60];

/// chunk 多久没有召回/新证据就归档。和召回那边的冷区定义共用同一个常量：
/// 60 天热 → 60–90 天冷 → 90 天归档。
const CHUNK_FORGET_DAYS: i64 = crate::memory::CHUNK_LIFETIME_DAYS;

/// 归档/被取代之后保留多久再硬删。
const ARCHIVE_GRACE_DAYS: i64 = 30;

/// active 深度条目超过这个数就值得跑一次维护。
const MAX_ACTIVE: usize = 500;

/// 一次维护最多看多少条深度记忆做近邻合并。全库两两比较是 O(N²)，几万条时
/// 会把一次做梦拖成分钟级；只取最近活跃的一批，剩下的靠 ETL 写入时的最近邻
/// 合并兜底。合并窗口和「active 超过 500」是两件事：后者只是触发条件。
const MAINTENANCE_SCAN: usize = 600;

/// 一次维护最多归档多少条到期 chunk。到期量很大时分批处理，下一轮继续。
const MAX_FORGET: usize = 500;

/// 一次维护最多补算多少条 stale 向量。
const MAX_REEMBED: usize = 64;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const MINUTE_MS: i64 = 60 * 1000;

/// 时间戳 / 回填状态的 meta 键。时间戳只在**真正成功**后写，失败走退避。
const LAST_SUCCESS_KEY: &str = "last_dream_success_at";
const LAST_ATTEMPT_KEY: &str = "last_dream_attempt_at";
const FAIL_COUNT_KEY: &str = "dream_fail_count";
const NEXT_TRY_KEY: &str = "dream_next_try_at";
const BACKFILL_KEY: &str = "backfill_started_at";
/// 上一轮 ETL 正好装满一批、队列里还有剩下的。下一次触发不必再等 30 条，
/// 先把尾巴搬完（计划里的「例外 2：清队列」）。`0`/空 = 没有尾巴。
const DRAIN_KEY: &str = "dream_drain_pending";
const LAST_MAINTENANCE_KEY: &str = "last_deep_maintenance_at";



/// 一条 chunk 正文最多多少字符。
///
/// 注入额度按字符算（深度记忆一共只有约 1200 字符），一条 500 字的「记忆」能把它
/// 一个人吃光。所以这是**拦截**用的上限、不是目标值。`fact` 用更宽的 200 字符
/// 上限，见 [`compose_sources`]。
pub(crate) const MAX_MEMORY_CHARS: usize = 80;

/// 一次做梦最多同步多少条**用户手动编辑过**的日常记忆。
/// 和 ETL 的批次分开算：编辑是紧急触发，不该被几万条存量拖住。
const MAX_MANUAL: usize = 20;

/// 一次做梦的完整结果。
#[derive(Debug, Default)]
pub struct DreamOutcome {
    /// 这次真的做了梦没有。没到间隔时间时是 false。
    pub ran: bool,
    pub detail: DreamDetail,
    /// 没做 / 做不了的原因，给界面看。**绝不静默**
    pub note: Option<String>,
}

/// 「此刻有一次做梦正在跑」。
///
/// ## 为什么需要它
/// 去抖（[`DEBOUNCE_MINUTES`]）挡的是「隔了一小会儿又想来一次」，挡不住**同时在跑**：
/// 两次对话几乎同时结束的话，两个 `dream_if_due` 会在各自读时间戳的那一刻都看到
/// 「够久了」，于是两个做梦并行——它们读同一份列表、各自算出一份写入计划，
/// 后落库的那个是基于**过时**的列表下的判断，而维护会合并/删除数据、不可逆。
static DREAMING: AtomicBool = AtomicBool::new(false);

/// 「我在做梦」的令牌，丢掉即归还。
///
/// 写成 RAII 而不是手写 `store(false)`：下面那条路有好几个 `return`（开关关了、
/// 读库失败、正在退避、去抖没过），漏掉任何一条就是「做梦从此再也不发生」——
/// 而那个症状（「它怎么不记东西了」）和别的毛病长得一模一样，极难倒推。
struct DreamGuard;

impl DreamGuard {
    fn acquire() -> Option<Self> {
        DREAMING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| DreamGuard)
    }
}

impl Drop for DreamGuard {
    fn drop(&mut self) {
        DREAMING.store(false, Ordering::Release);
    }
}

/// 后台做一次梦（如果该做）。失败不打扰用户。
///
/// 调用点有三处，都只是「塞一个 future」：两条发送路径的收尾（深度
/// `deep::commands::send_message_deep`、基础 `commands::send_message`，各自排在
/// `spawn_organize` 后面）和应用启动（`lib.rs`，顺带把上次没做完的队列接上）。
///
/// ## 基础路径为什么也调
/// 基础路径同样会整理出日常记忆，素材是现成的；而做梦本身不再依赖聊天模型
/// （`dream_now` 只用 embedding），所以它不再是「深度对话专属」的副作用。
/// 开关判断留给 `spawn` 内部：深度AI 或做梦任一关着就直接返回，基础路径绕不过去。
/// 这也不破坏单向依赖——`commands.rs` 只调 `deep::dream` 这一个公开入口。
///
/// ## 为什么把「开关」判断放在 spawn 里面
/// 调用方是收尾代码，不该为了省一次 spawn 而多读一次库——而 `spawn` 一次的开销
/// 就是往运行时的队列里塞一个 future。判断放这里，调用方只有一行。
///
/// ## 并发闸门为什么在**这里**，不在 `dream_now` / `dream_if_due` 里
/// 那两个函数**测试直接调**（见文件末尾那一片），而 cargo 的测试是同进程多线程
/// 并行跑的：把全局标志放进去，测试之间会互相挡——`no_model_means_nothing_is_promoted`
/// 断言的是「有 error」，被挡下来的那次没有 error，于是变成随机红。
/// 生产的两个入口（这里和 [`spawn_backfill`]）都在 spawn 出来的线程里拿闸门，
/// 放这儿既够用又不误伤测试。
pub fn spawn_if_enabled(db: Arc<Mutex<Connection>>, http: reqwest::Client) {
    tauri::async_runtime::spawn(async move {
        // 开关一次读齐（都在库里，没必要拿两次锁）。总开关也要看：做梦是深度能力，
        // 总开关关着的时候不该有任何深度侧的副作用。
        let wanted = match db.lock() {
            Ok(conn) => super::enabled(&conn) && super::settings::dreaming_enabled(&conn),
            Err(_) => false,
        };
        if !wanted {
            return;
        }

        // 上一次还没做完就走开。**放在开关检查之后**：关着的时候静默返回是应该的，
        // 不该往 stderr 里写一句「上次还没做完」（那会让人以为是并发问题去查）。
        let Some(_dreaming) = DreamGuard::acquire() else {
            eprintln!("[梦境] 上一次做梦还没结束，这次跳过。");
            return;
        };

        let out = dream_if_due(&db, &http).await;

        // 淘汰了东西、出错了、或者有指令没落地——三种都值得在日志里留一行。
        // 这些都是界面上看不见的事（长期记忆不给看，用户定的），stderr 就是唯一出口。
        if out.detail.error.is_some()
            || !out.detail.dropped.is_empty()
            || !out.detail.ignored.is_empty()
        {
            eprintln!(
                "[梦境] 跑了={} 淘汰={} 没用上={} 错误={:?}",
                out.ran,
                out.detail.dropped.len(),
                out.detail.ignored.len(),
                out.detail.error
            );
        }
    });
}

/// 该不该做梦；该就做。**去抖在函数内部**，所以调用方可以随便调。
///
/// 调用点跟 `organize_once` 一样（每轮对话结束）。锁纪律也跟那边一样：
/// **持有 `Connection` 时不 `.await`**，纯数据库的段落自己拿锁、拿完就还。
pub async fn dream_if_due(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
) -> DreamOutcome {
    let lock = || db.lock().map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()));

    // embedding 才是做梦的必要条件；这条链不调用对话模型。
    let now = db::now_ms();
    let snap = {
        let Ok(conn) = lock() else {
            return DreamOutcome {
                note: Some("数据库锁坏了，这次做梦跳过。".into()),
                ..Default::default()
            };
        };
        // 一次读齐判据需要的东西，锁随即释放。
        let corrections = db::count_pending_corrections(&conn).unwrap_or(0);
        let manual_edits = db::count_manual_edits(&conn).unwrap_or(0);
        let backfill = meta_i64(&conn, BACKFILL_KEY).is_some();
        let last_attempt = meta_i64(&conn, LAST_ATTEMPT_KEY);
        let next_try = meta_i64(&conn, NEXT_TRY_KEY);
        let retention_days = crate::memory::daily_retention_days(&conn).unwrap_or(15);
        // 升级存量 + 改版前攒下的旧日常**不算进正常触发**：回填没点开始之前，
        // 做梦不许为了它们发 embedding 请求（用户要求手动开始）。见 [`trigger_since`]。
        let since = trigger_since(&conn);
        let pending_trigger = db::count_unprocessed_daily_since(&conn, since).unwrap_or(0);
        let oldest = db::oldest_unprocessed_daily_since(&conn, since).unwrap_or(None);
        let drain_pending = meta_i64(&conn, DRAIN_KEY).is_some();
        (
            pending_trigger,
            corrections,
            manual_edits,
            oldest,
            backfill,
            drain_pending,
            last_attempt,
            next_try,
            retention_days,
        )
    };
    let (
        pending_trigger,
        corrections,
        manual_edits,
        oldest,
        backfill,
        drain_pending,
        last_attempt,
        next_try,
        retention_days,
    ) = snap;

    // 失败退避：embedding 服务/网络坏掉时不要每轮重试。用户更正只绕过「30 条」这个门槛，
    // **不绕过退避**——embedding 服务坏着的时候，每来一条更正就打一次网络，
    // 只会把错误刷得更响。用户重新保存接入点或点回填会清掉退避。
    if let Some(next) = next_try
        && now < next
    {
        return DreamOutcome {
            note: Some(format!(
                "上次失败后正在退避，{} 分钟后再试。",
                (next - now + MINUTE_MS - 1) / MINUTE_MS
            )),
            ..Default::default()
        };
    }

    // 保留期到期只看 `pending_trigger`：升级上来的老库（425 条）要么在回填里
    // （此时不筛），要么根本不该被这一条例外拉起来花 embedding 的钱。
    let retention_due = oldest
        .map(|t| now - t >= retention_days * DAY_MS)
        .unwrap_or(false);
    // 例外 2：上次没搬完（失败计数非 0，或上一批装满了但还有剩余）或正在回填，
    // 就算不到 30 条也继续消化。
    let drain =
        pending_trigger > 0 && (backfill || drain_pending || meta_fail_count(db) > 0);

    let should_run = pending_trigger >= PENDING_TRIGGER
        || corrections > 0
        || manual_edits > 0
        || drain
        || retention_due
        || pending_trigger > 0 && backfill;
    if !should_run {
        // 老库里总 pending 可能是 425，但没点回填时 `pending_trigger` 只有升级后
        // 新增的那几条；说明里报前者会让人以为「400 多条都不跑」，报后者才对。
        return DreamOutcome {
            note: Some(format!(
                "还没到时候：待处理 {pending_trigger} 条（满 {PENDING_TRIGGER} 条才跑；\
                 更正、手动编辑、保留期到期会提前触发）。"
            )),
            ..Default::default()
        };
    }

    // 去抖：成功也至少隔 30 分钟。更正、手动编辑、存量回填立即跑——用户刚改了
    // 记忆或点「开始回填」，让他再等半小时没有道理；两者都按批处理，不会把一轮
    // 对话拖住。
    let urgent = corrections > 0 || manual_edits > 0 || backfill;
    if !urgent
        && let Some(last) = last_attempt
        && now - last < DEBOUNCE_MINUTES * MINUTE_MS
    {
        return DreamOutcome {
            note: Some(format!(
                "{} 分钟前刚做过，再等一会儿。",
                (now - last) / MINUTE_MS
            )),
            ..Default::default()
        };
    }

    dream_now(db, http, now).await
}

/// 用户点了「开始回填」之后，**连续按批消化**，不必等到下一次对话。
///
/// `dream_if_due` 每次最多处理 [`MAX_ETL`] 条；425 条存量要分很多轮。只跑一轮的话
/// 用户点完看到 pending 从 425 变成 375，然后就停在那里等下一轮对话——那不是
/// 「点一次后自动分批」的意思。这里在后台把剩下的批次串起来：
///
/// - 每批之间让出 500ms，避免一直占着 CPU；
/// - 任一批失败就停（失败退避由 `dream_now` 写好，下一次正常触发再来）；
/// - 回填标记被撤掉、或开关被关，就立刻停。
pub fn spawn_backfill(db: Arc<Mutex<Connection>>, http: reqwest::Client) {
    tauri::async_runtime::spawn(async move {
        // 单飞：正常做梦可能正好在跑。**等它结束**，不要直接退出——用户点的是
        // 「开始回填」，不是「如果正好没人在做梦就回填」。等 5 分钟还拿不到就放弃，
        // 下一次触发会接着消化（`backfill` 标记还在）。
        let mut held = None;
        for _ in 0..600 {
            let wanted = match db.lock() {
                Ok(conn) => {
                    super::enabled(&conn)
                        && super::settings::dreaming_enabled(&conn)
                        && backfill_started_at(&conn).is_some()
                }
                Err(_) => false,
            };
            if !wanted {
                return;
            }
            if let Some(g) = DreamGuard::acquire() {
                held = Some(g);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let Some(_dreaming) = held else {
            eprintln!("[梦境] 上一次做梦一直没结束，回填这次先放弃，下次触发再续。");
            return;
        };
        loop {
            let wanted = match db.lock() {
                Ok(conn) => {
                    super::enabled(&conn)
                        && super::settings::dreaming_enabled(&conn)
                        && backfill_started_at(&conn).is_some()
                }
                Err(_) => false,
            };
            if !wanted {
                break;
            }

            let out = dream_if_due(&db, &http).await;

            // 失败停在这里：`dream_now` 已经记了退避，继续打只会放大错误。
            if out.detail.error.is_some() {
                break;
            }

            let pending = db
                .lock()
                .map(|conn| db::count_unprocessed_daily(&conn).unwrap_or(0))
                .unwrap_or(0);
            let still_backfilling = db
                .lock()
                .map(|conn| backfill_started_at(&conn).is_some())
                .unwrap_or(false);
            if pending == 0 || !still_backfilling {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    });
}

fn meta_i64(conn: &Connection, key: &str) -> Option<i64> {
    db::get_meta(conn, key)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<i64>().ok())
}

fn meta_fail_count(db: &Arc<Mutex<Connection>>) -> i64 {
    let Ok(conn) = db.lock() else { return 0 };
    meta_i64(&conn, FAIL_COUNT_KEY).unwrap_or(0)
}

fn set_meta_i64(conn: &Connection, key: &str, value: i64) {
    let _ = db::set_meta(conn, key, &value.to_string());
}

/// 存量回填是不是已经开始过。设置页据此决定显示「开始回填」还是进度。
pub fn backfill_started_at(conn: &Connection) -> Option<i64> {
    meta_i64(conn, BACKFILL_KEY)
}

/// 正常触发和正常 ETL 的起点。`None` = 不筛（回填在跑）。
///
/// 两个分界取晚的那个：
/// - `MEMORY_UPGRADE_KEY`：老版本升级上来的存量，等回填才处理；
/// - `DAILY_ADMISSION_SINCE_KEY`：2026-11-19 之前攒下的未处理日常行。它们既不是
///   用户点回填要处理的「升级存量」，也不该被正常 ETL 顺带消化——用户选的是
///   「不自动删、不自动跑，留给手动删除或开始回填」。
///
/// 不做这一步的话，`count_unprocessed_daily_since` 会把它们算进 30 条触发阈值，
/// 梦境永远处于「待处理 400 条」的状态，每跑一批都在替旧数据花钱。
fn trigger_since(conn: &Connection) -> Option<i64> {
    if meta_i64(conn, BACKFILL_KEY).is_some() {
        return None;
    }
    match (
        meta_i64(conn, db::MEMORY_UPGRADE_KEY),
        meta_i64(conn, db::DAILY_ADMISSION_SINCE_KEY),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// 配置变了 / 用户点了回填：清掉失败退避和去抖。
///
/// 用户刚把 embedding 地址改对，却还要等 60 分钟退避结束，看起来就像「改了没用」。
pub fn reset_schedule(conn: &Connection) {
    let _ = db::set_meta(conn, NEXT_TRY_KEY, "");
    let _ = db::set_meta(conn, FAIL_COUNT_KEY, "0");
    let _ = db::set_meta(conn, LAST_ATTEMPT_KEY, "");
}

/// 用户点了「开始回填」。之后每次做梦按批消化，pending 清零时自动撤掉标记
/// （见 [`dream_now`]）。
pub fn start_backfill(conn: &Connection, now: i64) -> Result<()> {
    reset_schedule(conn);
    db::set_meta(conn, BACKFILL_KEY, &now.to_string())
}

/// 撤掉回填标记。删掉 embedding 接入点、**并且内置模型也不可用**时调用——
/// 否则界面上会一直显示「存量回填进行中」，而每一批其实都会失败。
/// 内置可用时会回落到内置模型，回填可以照常继续，所以不取消。
pub fn cancel_backfill(conn: &Connection) -> Result<()> {
    db::set_meta(conn, BACKFILL_KEY, "")
}

pub fn last_success_at(conn: &Connection) -> Option<i64> {
    meta_i64(conn, LAST_SUCCESS_KEY)
}

pub fn last_maintenance_at(conn: &Connection) -> Option<i64> {
    meta_i64(conn, LAST_MAINTENANCE_KEY)
}

/// 真的做一次梦：向量 ETL + 更正传播 + 确定性维护。
///
/// 不再要求 `hits` 攒够。旧链路卡死的根因（425 条 daily、417 条 `hits=0`）在
/// 向量这里不存在：每条未处理的日常记忆先算向量，再按近邻聚簇；簇的支持度和
/// 跨会话数决定它沉淀成 `fact` 还是 `chunk`。
///
/// 所有写入分成「读快照 → 等 embedding → 拿锁写」三段，**不持锁等网络**。
pub async fn dream_now(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    now: i64,
) -> DreamOutcome {
    let lock = || db.lock().map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()));

    let mut out = DreamOutcome {
        ran: true,
        ..Default::default()
    };

    let rt = match lock().and_then(|conn| embedding::resolve(&conn)) {
        Ok(Some(rt)) => rt,
        Ok(None) => {
            // 走到这里说明**内置模型也不可用**（`resolve` 没配置时会回落内置）。
            // 否则「没配置」现在不再是停摆理由，用户要知道是文件出了问题。
            let msg = "找不到可用的 embedding：内置模型文件缺失，也没有配置其它接入点。\
                       去「设置 → 深度设置」看看状态，或重新安装 Kivai。"
                .to_string();
            out.ran = false;
            out.note = Some(msg.clone());
            out.detail.error = Some(msg.clone());
            // 没配置也算一次失败：不记退避的话，每发一条消息都会再进这里一次。
            // 用户保存接入点时会清掉退避（`reset_schedule`）。
            if let Ok(conn) = lock() {
                let _ = db::set_meta(&conn, embedding::LAST_ERROR_KEY, &msg);
            }
            backoff(db, now);
            return out;
        }
        Err(e) => {
            let msg = format!("读 embedding 配置失败：{e}");
            out.ran = false;
            out.note = Some(msg.clone());
            out.detail.error = Some(msg.clone());
            if let Ok(conn) = lock() {
                let _ = db::set_meta(&conn, embedding::LAST_ERROR_KEY, &msg);
            }
            backoff(db, now);
            return out;
        }
    };

    // 记录「尝试过」的时间：去抖用它，失败退避也用它。**成功时间另存**，
    // 失败不会把 `last_dream_success_at` 往后推。
    if let Ok(conn) = lock() {
        set_meta_i64(&conn, LAST_ATTEMPT_KEY, now);
    }

    // 这一批开始前队列里有多少（只算触发里会计数的那部分；回填没开始时排除
    // 升级前的存量）。和 ETL 之后对比，用来判断「这一批装满了、还有剩余」。
    let pending_before = lock()
        .and_then(|conn| db::count_unprocessed_daily_since(&conn, trigger_since(&conn)))
        .unwrap_or(0);

    let stats = match etl_once(db, http, &rt, now).await {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("日常记忆 ETL 失败：{e}");
            out.ran = false;
            out.detail.error = Some(msg.clone());
            out.note = Some(
                "这一轮没沉淀成功，已按退避重试。查一下 embedding 接入点还能不能用。".into(),
            );
            if let Ok(conn) = lock() {
                let _ = db::set_meta(&conn, embedding::LAST_ERROR_KEY, &msg);
            }
            backoff(db, now);
            log_phase(
                db,
                now,
                "etl",
                &DreamDetail {
                    error: out.detail.error.clone(),
                    ..Default::default()
                },
            );
            return out;
        }
    };
    out.detail.added = stats.added.clone();
    out.detail.ignored = stats.ignored.clone();
    if !stats.added.is_empty() || !stats.ignored.is_empty() {
        log_phase(
            db,
            now,
            "etl",
            &DreamDetail {
                added: stats.added.clone(),
                ignored: stats.ignored.clone(),
                ..Default::default()
            },
        );
    }

    // 「例外 2」的记账：一批装满 [`MAX_ETL`] 且还有剩余 → 记下尾巴，下一次触发
    // 不必再等 30 条。回填有自己的连续循环（`spawn_backfill`），这里只在正常
    // 路径记；尾巴搬完、或这一批没装满，就把标记清掉。
    let (pending_after, backfill_now) = lock()
        .and_then(|conn| {
            let backfill = meta_i64(&conn, BACKFILL_KEY).is_some();
            db::count_unprocessed_daily_since(&conn, trigger_since(&conn)).map(|n| (n, backfill))
        })
        .unwrap_or((0, false));
    if let Ok(conn) = lock() {
        let more = pending_before.saturating_sub(pending_after) >= MAX_ETL && pending_after > 0;
        let _ = db::set_meta(&conn, DRAIN_KEY, if more && !backfill_now { "1" } else { "" });
    }

    if let Err(e) = propagate_corrections(db, http, &rt, now).await {
        out.detail.error = Some(format!("更正传播失败：{e}"));
        // 更正没传完不阻断后面的维护：下一次做梦还会看到 `correction_pending`。
    }

    // 面板里手动改过的日常记忆：promoted 的替换原 chunk，没 promoted 的按新
    // 增量走一次特殊比对。和更正一样，没同步完不阻断维护——`manual_edit_at`
    // 还在，下一次做梦会接着处理。
    let manual = match apply_manual_edits(db, http, &rt, now).await {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("手动编辑同步失败：{e}");
            out.detail.error = Some(match out.detail.error.take() {
                Some(prev) => format!("{prev}；{msg}"),
                None => msg,
            });
            ManualStats::default()
        }
    };
    if !manual.added.is_empty() || !manual.ignored.is_empty() {
        log_phase(
            db,
            now,
            "manual",
            &DreamDetail {
                added: manual.added.clone(),
                ignored: manual.ignored.clone(),
                ..Default::default()
            },
        );
    }
    out.detail.added.extend(manual.added.iter().cloned());
    out.detail.ignored.extend(manual.ignored.iter().cloned());

    let pending_left = lock()
        .and_then(|conn| db::count_unprocessed_daily(&conn))
        .unwrap_or(0);
    let backfill = lock()
        .map(|conn| meta_i64(&conn, BACKFILL_KEY).is_some())
        .unwrap_or(false);
    // 回填清完：先撤掉标记，再允许这一次跑全量维护（回填期间不做）。
    let finished_backfill = backfill && pending_left == 0;
    if finished_backfill
        && let Ok(conn) = lock()
    {
        let _ = db::set_meta(&conn, BACKFILL_KEY, "");
    }
    if (!backfill || finished_backfill) && maintenance_due(db, now) {
        match maintenance_once(db, http, &rt, now).await {
            Ok((merged, archived, deleted)) => {
                // 不可逆的改动留证据：`dreams` 表是唯一能回头查「它原来写了什么、
                // 为什么少了一条」的地方（长期记忆界面上不显示）。
                // `added` 放合并后的新文本，和 `dropped` 里那几条原文同一行，
                // 对照着看就是「改前 / 改后」。
                if !merged.is_empty() || !archived.is_empty() || !deleted.is_empty() {
                    log_phase(
                        db,
                        now,
                        "maintenance",
                        &DreamDetail {
                            added: merged.clone(),
                            dropped: archived.clone(),
                            ignored: deleted.clone(),
                            ..Default::default()
                        },
                    );
                }
                out.detail.added.extend(merged);
                out.detail.dropped.extend(archived);
                out.detail.ignored.extend(deleted);
                if let Ok(conn) = lock() {
                    set_meta_i64(&conn, LAST_MAINTENANCE_KEY, now);
                }
            }
            Err(e) => {
                out.detail.error = Some(format!("深度记忆维护失败：{e}"));
            }
        }
    }

    // 成功：清退避、盖成功时间、清 embedding 错误。**只在真正做完 ETL 后盖**。
    if let Ok(conn) = lock() {
        set_meta_i64(&conn, LAST_SUCCESS_KEY, now);
        set_meta_i64(&conn, FAIL_COUNT_KEY, 0);
        let _ = db::set_meta(&conn, NEXT_TRY_KEY, "");
        embedding::clear_error(&conn);
    }

    if stats.added.is_empty() && manual.applied == 0 && out.detail.error.is_none() {
        out.note = Some(format!(
            "这次处理了 {} 条日常记忆，没有新增深度条目。",
            stats.processed
        ));
    } else if manual.applied > 0 && out.detail.error.is_none() {
        out.note = Some(format!(
            "这次处理了 {} 条日常记忆，同步了 {} 条手动编辑。",
            stats.processed, manual.applied
        ));
    }
    if let Some(note) = &out.detail.error {
        out.note = Some(note.clone());
    }
    out
}

fn backoff(db: &Arc<Mutex<Connection>>, now: i64) {
    let Ok(conn) = db.lock() else { return };
    let fail = meta_i64(&conn, FAIL_COUNT_KEY).unwrap_or(0).max(0) as usize;
    let minutes = BACKOFF_MINUTES[fail.min(BACKOFF_MINUTES.len() - 1)];
    set_meta_i64(&conn, FAIL_COUNT_KEY, (fail + 1) as i64);
    set_meta_i64(&conn, NEXT_TRY_KEY, now + minutes * MINUTE_MS);
}

#[derive(Default, Debug)]
struct EtlStats {
    processed: usize,
    added: Vec<String>,
    ignored: Vec<String>,
}

/// 一批日常记忆：算向量 → 聚簇 → 写深度 chunk/fact → 标记已处理。
async fn etl_once(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: &embedding::Runtime,
    now: i64,
) -> Result<EtlStats> {
    let (items, upgrade_at) = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let upgrade_at = meta_i64(&conn, db::MEMORY_UPGRADE_KEY);
        // 回填没点开始：只消化升级后新增的、以及改版后新写的日常。否则 ETL 按
        // 「最老优先」取 50 条，会把几百条老数据排在新数据前面，既违背「手动开始」
        // 也永远轮不到新行。
        let since = trigger_since(&conn);
        (db::list_unprocessed_daily(&conn, since, MAX_ETL)?, upgrade_at)
    };
    if items.is_empty() {
        return Ok(EtlStats::default());
    }

    let texts: Vec<String> = items.iter().map(|m| m.content.clone()).collect();
    let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
    for chunk in texts.chunks(embedding::BATCH) {
        vectors.extend(embedding::embed_batch(http, rt, chunk).await?);
    }

    // 日常向量**不落库**（2026-11-19 删除）：聚类直接用上面算好的内存值，
    // `memory_vectors` 的读路径只服务深度层。以前每批日常都写一遍，白占存储，
    // 还会让 `vector_cache` 的整代失效——下一轮召回要重读最多 7000 条热向量。

    // 现有的活跃深度条目，用来做「新日常是否已经在深度层里」的判重。
    let mut deep = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let list = db::list_deep_memories(&conn, true)?;
        // 只读深度条目的向量。之前 `list_vectors` 把日常层的向量也一起读出来，
        // 这里根本用不上——库越大，这处浪费越明显。
        let ids: Vec<String> = list.iter().map(|m| m.id.clone()).collect();
        let mut map: HashMap<String, Vec<f32>> =
            db::vectors_for_ids(&conn, &rt.model_key(), &ids)?
                .into_iter()
                .collect();
        list.into_iter()
            .map(|m| {
                let v = map.remove(&m.id).unwrap_or_default();
                (m, v)
            })
            .collect::<Vec<(Memory, Vec<f32>)>>()
    };

    // 老库里已经存在的深度条目（升级前的 2 条）没有向量。它们**正文一个字都不动**，
    // 只补一条派生向量，这样第一次做梦之后它们也能参与语义召回。顺带把换模型
    // 留下的 stale 向量一起补掉，不必等维护阶段。
    let mut seed_warnings = Vec::new();
    let needs: Vec<(usize, String)> = deep
        .iter()
        .enumerate()
        .filter(|(_, (m, v))| {
            v.is_empty()
                || (rt.dim > 0 && v.len() != rt.dim as usize)
                || m.embedding_stale
        })
        .map(|(i, (m, _))| (i, m.content.clone()))
        .take(MAX_REEMBED)
        .collect();
    for batch in needs.chunks(embedding::BATCH) {
        let texts: Vec<String> = batch.iter().map(|(_, t)| t.clone()).collect();
        match embedding::embed_batch(http, rt, &texts).await {
            Ok(vs) => {
                let conn = db
                    .lock()
                    .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                for ((idx, _), v) in batch.iter().zip(vs) {
                    db::upsert_vector(
                        &conn,
                        &deep[*idx].0.id,
                        &rt.model_key(),
                        &v,
                        v.len() as u32,
                    )?;
                    deep[*idx].1 = v;
                }
            }
            Err(e) => seed_warnings.push(format!("深度向量补算失败：{e}")),
        }
    }

    // 升级前就存在的那 2 条深度记忆：用户明确要求正文/层级/时间都不动。
    // 它们可以参与「新日常是否已存在」的判重（只读），但**不能**被 ETL 合并改写。

    // 阈值跟当前模型走：内置的 bge-small-zh 和 bge-m3 的余弦分布差得很远。
    let (cluster_cos, merge_cos) = embedding::cos_thresholds(&rt.model_key());
    // fact 和 chunk **分开聚簇**：两条内容再像，一条是模型标的新事实、一条是
    // 经历，也不能并成一个深度条目——它们的时间寿命和召回地位完全不同。
    let groups = group_indices_by_kind(&items, &vectors, cluster_cos);
    let mut stats = EtlStats {
        processed: items.len(),
        ignored: seed_warnings,
        ..Default::default()
    };

    for (kind, group) in groups {
        let first = &items[group[0]];
        let support = group.len() as i64
            + group
                .iter()
                .map(|i| items[*i].hits.min(3))
                .sum::<i64>()
                / 2;
        // 归属由日常行自己的 `kind` 决定：模型标过 `add` 的事实落成 fact 行，
        // 跟着做梦进深度层时仍然沉淀成 fact；其余经历沉淀成 chunk。不再用
        // support/跨会话这类计数去猜——同一句话说三遍也不等于它是事实。
        let content = pick_cluster_content(&items, &group, kind);

        // 在已有深度条目里找最近邻。找到就合并/加分，不新增。
        let mut matched: Option<usize> = None;
        let mut best = 0.0f32;
        for (i, (m, v)) in deep.iter().enumerate() {
            // 只和同 kind 的已有深度条目比：fact 不能并进 chunk，反之亦然。
            if m.kind != kind {
                continue;
            }
            if v.len() != vectors[group[0]].len() {
                continue;
            }
            if upgrade_at.map_or(false, |up| m.created_at < up) {
                continue;
            }
            let cos = embedding::cosine(&vectors[group[0]], v);
            if cos > best {
                best = cos;
                matched = Some(i);
            }
        }

        if let Some(i) = matched.filter(|_| best >= merge_cos) {
            let old = deep[i].0.clone();
            // 合并进 fact 的条目仍然是 fact，长度也按 fact 的 200 字上限收；
            // 合并进 chunk 的保持 chunk。ETL 自己不会把 chunk 升成 fact。
            let new_kind = old.kind;
            let merged = merge_text(&old.content, &content, if new_kind == MemoryKind::Fact { 200 } else { MAX_MEMORY_CHARS });
            let new_support = old.support_count + support;
            // 向量先算好（await 期间不持锁），再把「改深度条目 + 写向量 + 挂链接 +
            // 标日常已处理」收进同一个事务。少任何一步都会留下重跑出重复的窗口。
            let vector = match embed_one(http, rt, &merged).await {
                Ok(v) => Some(v),
                Err(e) => {
                    stats
                        .ignored
                        .push(format!("{}（向量没重算：{e}）", old.content));
                    None
                }
            };
            let ids: Vec<(String, String)> = group
                .iter()
                .map(|i| (items[*i].id.clone(), items[*i].content.clone()))
                .collect();
            {
                // 先拿深度写锁再拿 DB 锁（顺序不能反）。读旧条目到这里落库之间，
                // flush 可能已经 update/delete 了它；快照对不上就整簇放弃，不能
                // 拿旧正文盖掉用户刚做的改动。
                let _write = super::deep_write_lock()?;
                let conn = db
                    .lock()
                    .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                let tx = conn.unchecked_transaction()?;
                if !still_active_same(&tx, &old.id, &old.content)? {
                    stats.ignored.push(format!(
                        "{}（深度条目在处理前被改动，这一簇下次重试）",
                        old.content
                    ));
                    continue;
                }
                db::update_deep_memory(&tx, &old.id, &merged, new_kind, new_support)?;
                if let Some(v) = &vector {
                    db::upsert_vector(&tx, &old.id, &rt.model_key(), v, v.len() as u32)?;
                }
                for i in &group {
                    db::insert_memory_link(&tx, &old.id, &items[*i].id, &items[*i].content)?;
                }
                apply_pending_relations(&tx, &items, &group, &old.id, &mut stats.ignored)?;
                let marked = db::mark_daily_promoted(&tx, &ids, now)?;
                if marked != ids.len() {
                    stats.ignored.push(format!(
                        "{}（日常记忆在加工过程中被改动，这一簇下次重试）",
                        old.content
                    ));
                    continue;
                }
                tx.commit()?;
            }
            // 和下面维护合并同理：正文变了，内存里的向量必须跟着换；embedding
            // 没算成时清空，不能拿旧正文的向量继续比。
            deep[i].1 = vector.unwrap_or_default();
            deep[i].0.content = merged;
            deep[i].0.support_count = new_support;
            deep[i].0.kind = new_kind;
        } else {
            // 同上：先算向量，再一个事务落库。embedding 失败也照样沉淀（老行为），
            // 只是这一行暂时没有向量，维护阶段按 stale 补算。
            let vector = match embed_one(http, rt, &content).await {
                Ok(v) => Some(v),
                Err(e) => {
                    stats
                        .ignored
                        .push(format!("{}（向量没算成，下轮重试：{e}）", content));
                    None
                }
            };
            let ids: Vec<(String, String)> = group
                .iter()
                .map(|i| (items[*i].id.clone(), items[*i].content.clone()))
                .collect();
            let new = {
                let conn = db
                    .lock()
                    .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                let tx = conn.unchecked_transaction()?;
                let new = db::insert_deep_memory(
                    &tx,
                    &content,
                    kind,
                    first.source_session_id.as_deref(),
                    support,
                    group.iter().any(|i| items[*i].from_summary),
                )?;
                if let Some(v) = &vector {
                    db::upsert_vector(&tx, &new.id, &rt.model_key(), v, v.len() as u32)?;
                }
                for i in &group {
                    db::insert_memory_link(&tx, &new.id, &items[*i].id, &items[*i].content)?;
                }
                apply_pending_relations(&tx, &items, &group, &new.id, &mut stats.ignored)?;
                let marked = db::mark_daily_promoted(&tx, &ids, now)?;
                if marked == ids.len() {
                    tx.commit()?;
                    Some(new)
                } else {
                    None
                }
            };
            let Some(new) = new else {
                stats.ignored.push(format!(
                    "{}（日常记忆在加工过程中被改动，这一簇下次重试）",
                    content
                ));
                continue;
            };
            deep.push((new, vector.unwrap_or_default()));
            stats.added.push(content.clone());
        }
    }

    Ok(stats)
}

/// 把这一簇来源日常行上暂存的 `relate` 落成边，然后在同一个事务里清掉暂存。
///
/// 关联是辅助信息：目标快照对不上、已被删/合并/连满，都只跳过那一条边，绝不
/// 回滚已经写好的深度条目（判据和 `deep::flush` 完全共用）。
fn apply_pending_relations(
    conn: &Connection,
    items: &[Memory],
    group: &[usize],
    owner: &str,
    ignored: &mut Vec<String>,
) -> Result<()> {
    for i in group {
        let row = &items[*i];
        let rels = db::pending_relations(conn, &row.id)?;
        if rels.is_empty() {
            continue;
        }
        ignored.extend(super::flush::write_relations_with(conn, owner, &rels)?);
        db::clear_pending_relations(conn, &row.id)?;
    }
    Ok(())
}

/// 一条更正对一条深度条目的落库动作。
///
/// - `Update`：能在原条目里替换/重建，保留 id、链接和其它来源；
/// - `Supersede`：老链接没有来源原文（或重建缺来源），按 C1 兜底——旧条目
///   supersede，新建一条，链接整体搬过去。
enum CorrectionOp {
    Update {
        deep_id: String,
        /// 读出来时目标条目的正文。落库前要逐字复核，变了就整笔放弃。
        base: String,
        content: String,
        kind: MemoryKind,
        support: i64,
        vector: Option<Vec<f32>>,
    },
    Supersede {
        old_id: String,
        base: String,
        content: String,
        kind: MemoryKind,
        support: i64,
        vector: Option<Vec<f32>>,
    },
}

/// 用户更正传播：把更正后的日常原文写回它连着的深度条目，并重算向量。
async fn propagate_corrections(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: &embedding::Runtime,
    now: i64,
) -> Result<()> {
    let items = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        db::list_pending_corrections(&conn, MAX_ETL)?
    };
    if items.is_empty() {
        return Ok(());
    }

    for m in items {
        let links = {
            let conn = db
                .lock()
                .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
            db::linked_deep_sources(&conn, &m.id)?
        };

        // 先把每条要改的深度条目和它的新向量算好，await 全在锁外；落库放进一个
        // 事务。半途失败时下一次从完整状态重来，不会重复合并、不会重复累加支持度。
        let mut ops: Vec<CorrectionOp> = Vec::new();
        let mut had_active_link = false;
        for (deep_id, old_source) in links {
            let deep = {
                let conn = db
                    .lock()
                    .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                db::get_memory(&conn, &deep_id)?
            };
            let Some(deep) = deep.filter(|d| d.status == MemoryStatus::Active) else {
                continue;
            };
            had_active_link = true;
            let max = if deep.kind == MemoryKind::Fact {
                200
            } else {
                MAX_MEMORY_CHARS
            };

            // 1) 有来源快照且在正文里找得到：直接替换。这是绝大多数情况。
            let mut content = old_source
                .as_deref()
                .and_then(|old| replace_source_text(&deep.content, old, &m.content))
                .map(|s| truncate_chars(&s, max));

            // 2) 快照还在、但正文被截断/改写过，找不到旧说法：如果一条深度
            //    条目的所有来源都知道，就按来源重建，其它来源的事实不会丢。
            if content.is_none() && old_source.is_some() {
                let sources = {
                    let conn = db
                        .lock()
                        .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                    db::linked_sources_for_deep(&conn, &deep.id)?
                };
                let mut all_known = true;
                let mut texts = Vec::new();
                for (daily_id, text) in &sources {
                    if daily_id == &m.id {
                        texts.push(m.content.clone());
                    } else if let Some(t) = text {
                        if t.trim().is_empty() {
                            all_known = false;
                        } else {
                            texts.push(t.clone());
                        }
                    } else {
                        all_known = false;
                    }
                }
                if all_known && !texts.is_empty() {
                    content = Some(compose_sources(&texts, deep.kind));
                }
            }

            // 3) 老链接没有来源快照，或重建缺来源：C1 兜底。旧条目 supersede，
            //    新建一条；已知来源 + 这次的新文都带过去，链接整体搬走。
            let Some(content) = content else {
                let sources = {
                    let conn = db
                        .lock()
                        .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                    db::linked_sources_for_deep(&conn, &deep.id)?
                };
                let mut texts = Vec::new();
                for (daily_id, text) in &sources {
                    if daily_id == &m.id {
                        texts.push(m.content.clone());
                    } else if let Some(t) = text {
                        if !t.trim().is_empty() {
                            texts.push(t.clone());
                        }
                    }
                }
                if texts.is_empty() {
                    texts.push(m.content.clone());
                }
                let content = compose_sources(&texts, deep.kind);
                let vector = embed_one(http, rt, &content).await.ok();
                ops.push(CorrectionOp::Supersede {
                    base: deep.content.clone(),
                    old_id: deep.id,
                    content,
                    kind: deep.kind,
                    support: deep.support_count + 1,
                    vector,
                });
                continue;
            };

            let vector = embed_one(http, rt, &content).await.ok();
            ops.push(CorrectionOp::Update {
                base: deep.content.clone(),
                deep_id: deep.id,
                content,
                kind: deep.kind,
                support: deep.support_count + 1,
                vector,
            });
        }

        // 没有连到任何 active 深度条目（或者连着的都被删了）：当成一条新记忆沉淀。
        // **embedding 失败时不标已处理**：这条更正还要留到下一轮再试，
        // 标记掉就等于把它丢了（下次做梦不会再看到 `correction_pending`）。
        let new_chunk = if ops.is_empty() && !had_active_link {
            match embed_one(http, rt, &m.content).await {
                Ok(v) => Some(v),
                Err(_) => continue,
            }
        } else {
            None
        };

        // 先拿深度写锁再拿 DB 锁。目标在算向量的空窗里可能被 flush 改/删：
        // 全部复核通过才落库；任一不符就整笔放弃，保留 correction_pending，
        // 下一次做梦拿最新链接和正文重算（不能只跳一条，否则下次会重复累加 support）。
        let _write = super::deep_write_lock()?;
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let tx = conn.unchecked_transaction()?;
        let mut all_valid = true;
        for op in &ops {
            let (id, base) = match op {
                CorrectionOp::Update { deep_id, base, .. } => (deep_id, base),
                CorrectionOp::Supersede { old_id, base, .. } => (old_id, base),
            };
            if !still_active_same(&tx, id, base)? {
                all_valid = false;
                break;
            }
        }
        if !all_valid {
            continue;
        }
        for op in ops {
            match op {
                CorrectionOp::Update {
                    deep_id,
                    content,
                    kind,
                    support,
                    vector,
                    ..
                } => {
                    db::update_deep_memory(&tx, &deep_id, &content, kind, support)?;
                    if let Some(v) = &vector {
                        db::upsert_vector(&tx, &deep_id, &rt.model_key(), v, v.len() as u32)?;
                    }
                    db::set_memory_link_source(&tx, &deep_id, &m.id, &m.content)?;
                }
                CorrectionOp::Supersede {
                    old_id,
                    content,
                    kind,
                    support,
                    vector,
                    ..
                } => {
                    let new = db::insert_deep_memory(
                        &tx,
                        &content,
                        kind,
                        m.source_session_id.as_deref(),
                        support,
                        m.from_summary,
                    )?;
                    if let Some(v) = &vector {
                        db::upsert_vector(&tx, &new.id, &rt.model_key(), v, v.len() as u32)?;
                    }
                    db::move_memory_links(&tx, &old_id, &new.id)?;
                    db::move_memory_relations(&tx, &old_id, &new.id)?;
                    db::set_memory_link_source(&tx, &new.id, &m.id, &m.content)?;
                    db::set_memory_status(
                        &tx,
                        &old_id,
                        MemoryStatus::Superseded,
                        Some(&new.id),
                    )?;
                }
            }
        }
        if let Some(v) = new_chunk {
            // 跟着日常行自己的 kind 走：事实行的更正不能被沉淀成 chunk。
            let d = db::insert_deep_memory(
                &tx,
                &m.content,
                m.kind,
                m.source_session_id.as_deref(),
                2,
                m.from_summary,
            )?;
            db::insert_memory_link(&tx, &d.id, &m.id, &m.content)?;
            db::upsert_vector(&tx, &d.id, &rt.model_key(), &v, v.len() as u32)?;
        }
        // 条件写：传播期间用户又改了一次的话，这里会 0 行，事务回滚，
        // 下一次做梦拿最新内容重来。不能无条件清 pending。
        let marked = db::mark_daily_promoted(
            &tx,
            &[(m.id.clone(), m.content.clone())],
            now,
        )?;
        if marked == 1 {
            tx.commit()?;
        }
    }
    Ok(())
}

#[derive(Default, Debug)]
struct ManualStats {
    /// 真正同步成功（CAS 通过、事务提交）的条数。
    applied: usize,
    /// 写进 `dreams` 日志的正文：替换的也记，和合并日志一样能回头对照。
    added: Vec<String>,
    /// 这一轮没处理成、留到下一轮的说明。
    ignored: Vec<String>,
}

/// 用户手动编辑过的日常记忆 → 对应的深度条目（按 `kind` 保持 fact / chunk）。
///
/// 判据只有 `promoted_at` 这一个二进制开关：
///
/// - **已晋升**：`memory_links` 里连着的、同 `kind` 的 active 条目就是目标，
///   直接把它的正文换成用户的新文本，id / kind / support / relations 都不动，
///   只重算向量。fact 现在也能在面板上改，所以这条路径必须认 fact。
/// - **没晋升**（含「晋升过但链接已经没了」）：当成一条新增量，只在**同 kind**
///   的 active 条目里比对——正文完全相同就复用，余弦够近就替换，否则新建。
///
/// 落库前用 `clear_manual_edit` / `mark_manual_edit_promoted` 做 CAS：只有
/// `manual_edit_at` 和正文都还是读出来时的那份才清标记。这样同一次编辑只会
/// 生效一次；用户在同步期间又改了一次，就整笔回滚，下一轮按最新文本重来。
async fn apply_manual_edits(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: &embedding::Runtime,
    now: i64,
) -> Result<ManualStats> {
    let items = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        db::list_manual_edited_daily(&conn, MAX_MANUAL)?
    };
    if items.is_empty() {
        return Ok(ManualStats::default());
    }

    // fact 和 chunk 都收进来：面板改过的日常行，按它自己的 `kind` 在对应层里
    // 找目标/判重，绝不让一条 fact 被同步成 chunk（反之亦然）。
    let (merge_cos, upgrade_at, mut pool) = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let (_, merge_cos) = embedding::cos_thresholds(&rt.model_key());
        let upgrade_at = meta_i64(&conn, db::MEMORY_UPGRADE_KEY);
        let mut list = db::list_active_chunks(&conn)?;
        list.extend(db::list_active_facts(&conn)?);
        let ids: Vec<String> = list.iter().map(|m| m.id.clone()).collect();
        let mut map: HashMap<String, Vec<f32>> =
            db::vectors_for_ids(&conn, &rt.model_key(), &ids)?
                .into_iter()
                .collect();
        let list: Vec<(Memory, Vec<f32>)> = list
            .into_iter()
            .map(|m| {
                let v = map.remove(&m.id).unwrap_or_default();
                (m, v)
            })
            .collect();
        (merge_cos, upgrade_at, list)
    };
    let rewritable = |m: &Memory| upgrade_at.map_or(true, |up| m.created_at >= up);

    let mut stats = ManualStats::default();
    for row in items {
        let m = row.memory;
        let edit_at = row.edit_at;
        let content = truncate_chars(&m.content, MAX_MEMORY_CHARS);

        // 分支 A：这条日常已经晋升过，链接命中的、同 kind 的 active 条目就是目标。
        // kind 对不上（老数据/链接错挂）不能硬换，走分支 B 按新增量处理。
        let target = {
            let conn = db
                .lock()
                .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
            let links = db::linked_deep_sources(&conn, &m.id)?;
            let mut candidates: Vec<(Memory, bool)> = Vec::new();
            for (deep_id, source) in links {
                let Some(deep) = db::get_memory(&conn, &deep_id)? else {
                    continue;
                };
                if deep.status != MemoryStatus::Active || deep.kind != m.kind {
                    continue;
                }
                let contains = source.as_deref().is_some_and(|s| {
                    let s = s.trim();
                    !s.is_empty() && deep.content.contains(s)
                });
                candidates.push((deep, contains));
            }
            // 来源原文还在 chunk 正文里的优先；再看支持度，最后看新旧。
            candidates.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| b.0.support_count.cmp(&a.0.support_count))
                    .then_with(|| b.0.created_at.cmp(&a.0.created_at))
            });
            candidates.into_iter().next().map(|(m, _)| m)
        };

        if let Some(old) = target {
            // 正文变了，向量要重算；算失败也照样替换（标记 stale，维护阶段补），
            // 因为用户的新说法必须落地。
            let vector = embed_one(http, rt, &content).await.ok();
            let _write = super::deep_write_lock()?;
            let conn = db
                .lock()
                .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
            let tx = conn.unchecked_transaction()?;
            if !still_active_same(&tx, &old.id, &old.content)? {
                continue;
            }
            db::update_deep_memory(&tx, &old.id, &content, old.kind, old.support_count)?;
            if let Some(v) = &vector {
                db::upsert_vector(&tx, &old.id, &rt.model_key(), v, v.len() as u32)?;
            }
            db::set_memory_link_source(&tx, &old.id, &m.id, &content)?;
            if db::clear_manual_edit(&tx, &m.id, edit_at, &m.content)? != 1 {
                continue;
            }
            tx.commit()?;

            if let Some(ci) = pool.iter().position(|(c, _)| c.id == old.id) {
                pool[ci].0.content = content.clone();
                pool[ci].1 = vector.unwrap_or_default();
            }
            stats.applied += 1;
            stats.added.push(content);
            continue;
        }

        // 分支 B：没晋升（或链接已经没了）。当成一条新增量，只在同 kind 的
        // active 条目里比对。正文完全相同可以免算向量；否则余弦。
        let exact = pool.iter().position(|(c, _)| {
            c.kind == m.kind && rewritable(c) && c.content.trim() == content.as_str()
        });
        let mut vector = None;
        if exact.is_none() {
            match embed_one(http, rt, &content).await {
                Ok(v) => vector = Some(v),
                Err(e) => {
                    // 不算向量就没法判重。留着 `manual_edit_at`，下一轮再试。
                    stats
                        .ignored
                        .push(format!("{content}（向量没算成，下轮重试：{e}）"));
                    continue;
                }
            }
        }
        let matched = exact.or_else(|| {
            let v = vector.as_ref()?;
            let mut best: Option<usize> = None;
            let mut best_cos = 0.0f32;
            for (i, (c, cv)) in pool.iter().enumerate() {
                if c.kind != m.kind || !rewritable(c) || cv.len() != v.len() {
                    continue;
                }
                let cos = embedding::cosine(v, cv);
                if cos > best_cos {
                    best_cos = cos;
                    best = Some(i);
                }
            }
            best.filter(|_| best_cos >= merge_cos)
        });

        let _write = super::deep_write_lock()?;
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let tx = conn.unchecked_transaction()?;

        if let Some(i) = matched {
            let old = pool[i].0.clone();
            let rewritten = old.content.trim() != content.as_str();
            if !still_active_same(&tx, &old.id, &old.content)? {
                continue;
            }
            if rewritten {
                db::update_deep_memory(
                    &tx,
                    &old.id,
                    &content,
                    old.kind,
                    old.support_count + 1,
                )?;
                if let Some(v) = &vector {
                    db::upsert_vector(&tx, &old.id, &rt.model_key(), v, v.len() as u32)?;
                }
            }
            db::upsert_memory_link(&tx, &old.id, &m.id, &content)?;
            if db::mark_manual_edit_promoted(&tx, &m.id, edit_at, &m.content, now)? != 1 {
                continue;
            }
            tx.commit()?;

            if rewritten {
                pool[i].0.content = content.clone();
                pool[i].0.support_count = old.support_count + 1;
                pool[i].1 = vector.unwrap_or_default();
            }
            stats.applied += 1;
            stats.added.push(content);
            continue;
        }

        let new = db::insert_deep_memory(
            &tx,
            &content,
            m.kind,
            m.source_session_id.as_deref(),
            2,
            m.from_summary,
        )?;
        match &vector {
            Some(v) => db::upsert_vector(&tx, &new.id, &rt.model_key(), v, v.len() as u32)?,
            None => db::set_embedding_stale(&tx, &new.id, true)?,
        }
        db::upsert_memory_link(&tx, &new.id, &m.id, &content)?;
        if db::mark_manual_edit_promoted(&tx, &m.id, edit_at, &m.content, now)? != 1 {
            continue;
        }
        tx.commit()?;

        pool.push((new, vector.unwrap_or_default()));
        stats.applied += 1;
        stats.added.push(content);
    }

    Ok(stats)
}

/// 事务内复核：目标仍是 active 深度条目，且正文和读出来时一模一样。
///
/// 所有「读 → 算向量（await）→ 写」的路径都要用它。只靠共享连接锁挡不住这段
/// 空窗：flush 或另一条维护链在这期间改了正文，旧快照写回去就是静默覆盖。
fn still_active_same(conn: &Connection, id: &str, content: &str) -> Result<bool> {
    Ok(db::get_memory(conn, id)?
        .is_some_and(|m| m.status == MemoryStatus::Active && m.content.as_str() == content))
}

async fn embed_one(
    http: &reqwest::Client,
    rt: &embedding::Runtime,
    text: &str,
) -> Result<Vec<f32>> {
    let mut v = embedding::embed_batch(http, rt, &[text.to_string()]).await?;
    v.pop().ok_or_else(|| KivaiError::Msg("embedding 没有返回向量".into()))
}

/// 并查集聚类。`threshold` 以上视为同一簇。
fn cluster_indices(vectors: &[Vec<f32>], threshold: f32) -> Vec<Vec<usize>> {
    let n = vectors.len();
    let mut parent: Vec<usize> = (0..n).collect();

    fn find(parent: &mut [usize], x: usize) -> usize {
        let p = parent[x];
        if p != x {
            let root = find(parent, p);
            parent[x] = root;
        }
        parent[x]
    }

    for i in 0..n {
        for j in (i + 1)..n {
            if vectors[i].len() == vectors[j].len()
                && embedding::cosine(&vectors[i], &vectors[j]) >= threshold
            {
                let a = find(&mut parent, i);
                let b = find(&mut parent, j);
                if a != b {
                    parent[b] = a;
                }
            }
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        groups.entry(find(&mut parent, i)).or_default().push(i);
    }
    let mut out: Vec<Vec<usize>> = groups.into_values().collect();
    out.sort_by_key(|g| g[0]);
    out
}

/// 按 kind 分开聚簇。两条日常行的向量再像，fact 和 chunk 也不能进同一簇：
/// 它们沉淀成深度条目后的寿命和召回地位完全不同。顺序固定（先 chunk 后 fact），
/// 组内下标升序。
fn group_indices_by_kind(
    items: &[Memory],
    vectors: &[Vec<f32>],
    threshold: f32,
) -> Vec<(MemoryKind, Vec<usize>)> {
    let mut groups = Vec::new();
    for kind in [MemoryKind::Chunk, MemoryKind::Fact] {
        let idxs: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, m)| m.kind == kind)
            .map(|(i, _)| i)
            .collect();
        if idxs.is_empty() {
            continue;
        }
        let kind_vectors: Vec<Vec<f32>> = idxs.iter().map(|&i| vectors[i].clone()).collect();
        for g in cluster_indices(&kind_vectors, threshold) {
            groups.push((kind, g.into_iter().map(|j| idxs[j]).collect()));
        }
    }
    groups
}

/// 一组来源原文合成一段深度正文：取最长的一条；fact 再多带一条不同的说法。
fn compose_sources(sources: &[String], kind: MemoryKind) -> String {
    let mut texts: Vec<String> = sources
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    texts.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    texts.dedup();
    let max = if kind == MemoryKind::Fact { 200 } else { MAX_MEMORY_CHARS };
    let mut out = texts.first().cloned().unwrap_or_default();
    if kind == MemoryKind::Fact {
        for t in texts.iter().skip(1).take(2) {
            if out.contains(t.as_str()) {
                continue;
            }
            let candidate = format!("{out}；{t}");
            if candidate.chars().count() <= max {
                out = candidate;
            }
        }
    }
    truncate_chars(&out, max)
}

/// 一个簇沉淀成哪段文字。
fn pick_cluster_content(items: &[Memory], group: &[usize], kind: MemoryKind) -> String {
    let texts: Vec<String> = group
        .iter()
        .map(|i| items[*i].content.clone())
        .collect();
    compose_sources(&texts, kind)
}

/// 更正传播的第一步：把深度正文里的旧原文换成新说法。
///
/// 找不到旧原文时返回 `None`，由调用方退到「按来源重建」；重建也做不了才走
/// supersede 兜底。**不能在这里退化成追加**——那正是要修的问题。
fn replace_source_text(deep: &str, old: &str, new: &str) -> Option<String> {
    let old = old.trim();
    let new = new.trim();
    if old.is_empty() {
        return None;
    }
    if old == new || deep.trim() == new {
        return Some(deep.to_string());
    }
    if deep.contains(old) {
        Some(deep.replace(old, new))
    } else {
        None
    }
}

/// 去重合并后幸存者该继承的时间：两条里更晚的那个，**不是** `now`。
///
/// 合并不会产生新证据，把它当「再次听到」就会让每一条重复条目在每次维护时
/// 凭空续命 90 天（用户 2026-11-11 明确否定）。`last_evidence_at` 缺失的老行
/// 退回 `created_at`；`last_recalled_at` 两边都可能没有。
fn dedup_timestamps(keep: &Memory, drop: &Memory) -> (i64, Option<i64>) {
    let evidence_at = keep
        .last_evidence_at
        .unwrap_or(keep.created_at)
        .max(drop.last_evidence_at.unwrap_or(drop.created_at));
    let recalled_at = match (keep.last_recalled_at, drop.last_recalled_at) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    (evidence_at, recalled_at)
}

pub(crate) fn merge_text(old: &str, new: &str, max: usize) -> String {
    let old = old.trim();
    let new = new.trim();
    if old.is_empty() {
        return truncate_chars(new, max);
    }
    if new.is_empty() || old == new || old.contains(new) {
        return truncate_chars(old, max);
    }
    if new.contains(old) {
        return truncate_chars(new, max);
    }
    truncate_chars(&format!("{old}；{new}"), max)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let mut out: String = t.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 到维护时候了吗：新增深度 ≥20、活跃数超过上限、或者有到期 chunk。
fn maintenance_due(db: &Arc<Mutex<Connection>>, now: i64) -> bool {
    let Ok(conn) = db.lock() else { return false };
    let last = meta_i64(&conn, LAST_MAINTENANCE_KEY).unwrap_or(0);
    let new_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE tier = 'deep' AND created_at > ?1",
            rusqlite::params![last],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if new_count >= 20 {
        return true;
    }
    // 这两条判断都走 SQL 计数，不再把全表读成 `Vec<Memory>`：库大了以后
    // 「只是想问一下要不要维护」本身不该变成一次全表反序列化。
    if db::count_active_deep(&conn).unwrap_or(0) > MAX_ACTIVE {
        return true;
    }
    let cutoff = now - CHUNK_FORGET_DAYS * DAY_MS;
    let upgrade_at = meta_i64(&conn, db::MEMORY_UPGRADE_KEY);
    db::count_expired_chunks(&conn, cutoff, upgrade_at).unwrap_or(0) >= 20
}

/// 深度层维护：近邻合并、chunk 遗忘、归档宽限期后的硬删、stale 向量补算。
///
/// 返回 `(合并后的新文本, 被归档/取代的原文, 被硬删的原文)`，给 `dreams` 日志。
/// 新文本和原文放在同一行里，才能回头看出「哪几条被合成了哪一句」。
async fn maintenance_once(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    rt: &embedding::Runtime,
    now: i64,
) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    // 合并窗口是一个**有界**集合：最近活跃的 `MAINTENANCE_SCAN` 条。之前这里
    // 读全库再做两两比较，几万条时 O(N²) 会把一次做梦拖到分钟级；现在成本固定，
    // 新条目之间的重复也已经在 ETL 写入时按最近邻挡过一轮。
    let mut active = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let active = db::list_deep_for_maintenance(&conn, MAINTENANCE_SCAN)?;
        let ids: Vec<String> = active.iter().map(|m| m.id.clone()).collect();
        let mut map: HashMap<String, Vec<f32>> = db::vectors_for_ids(&conn, &rt.model_key(), &ids)?
            .into_iter()
            .collect();
        let mut list = Vec::with_capacity(active.len());
        for m in active {
            let v = map.remove(&m.id).unwrap_or_default();
            list.push((m, v));
        }
        list
    };

    let upgrade_at = db
        .lock()
        .ok()
        .and_then(|conn| meta_i64(&conn, db::MEMORY_UPGRADE_KEY));

    // 合并阈值同样跟模型走（内置 bge-small-zh 用 0.90，其它模型 0.93）。
    let (_, merge_cos) = embedding::cos_thresholds(&rt.model_key());

    let mut merged_texts = Vec::new();
    let mut dropped = Vec::new();
    let mut gone = Vec::new();

    // 1) 近邻合并。只保留一条，另一条标 superseded（下次维护的宽限期后才硬删）。
    let mut archived: HashSet<usize> = HashSet::new();
    let mut archived_ids: HashSet<String> = HashSet::new();
    for i in 0..active.len() {
        if archived.contains(&i) {
            continue;
        }
        for j in (i + 1)..active.len() {
            if archived.contains(&j) {
                continue;
            }
            // 升级前的老条目不动正文（用户 2026-11-06 的硬要求）：哪怕它和
            // 新条目几乎一样，也留着原样，只让它参与召回。
            if upgrade_at.map_or(false, |up| {
                active[i].0.created_at < up || active[j].0.created_at < up
            }) {
                continue;
            }
            if active[i].1.is_empty() || active[j].1.is_empty() {
                continue;
            }
            if active[i].1.len() != active[j].1.len() {
                continue;
            }
            if embedding::cosine(&active[i].1, &active[j].1) < merge_cos {
                continue;
            }
            // 旧的当幸存者：它在召回里出现过更久，保留它更符合直觉。
            let (keep, drop) = if active[i].0.created_at <= active[j].0.created_at {
                (i, j)
            } else {
                (j, i)
            };
            let merged = merge_text(
                &active[keep].0.content,
                &active[drop].0.content,
                if active[keep].0.kind == MemoryKind::Fact || active[drop].0.kind == MemoryKind::Fact {
                    200
                } else {
                    MAX_MEMORY_CHARS
                },
            );
            let kind = if active[keep].0.kind == MemoryKind::Fact
                || active[drop].0.kind == MemoryKind::Fact
            {
                MemoryKind::Fact
            } else {
                MemoryKind::Chunk
            };
            let support = active[keep].0.support_count + active[drop].0.support_count;
            // 去重合并**不是新证据**：两条已有条目说同一件事，合起来没有获得任何
            // 新信息。时间戳只能继承两条里更晚的那个，绝不能写 now——否则每合并
            // 一次就凭空续命 90 天（用户 2026-11-11 明确否定）。
            let (evidence_at, recalled_at) =
                dedup_timestamps(&active[keep].0, &active[drop].0);
            // 向量先在锁外算好，再一个事务写完：合并正文、把对方标 superseded、
            // 更新向量。分开写的话，半途崩溃重跑会把支持度再加一遍。
            let vector = embed_one(http, rt, &merged).await.ok();
            {
                // 同 ETL：先深度写锁再 DB 锁；算向量期间任一条被 flush 改/删，
                // 这对就跳过，下一次维护再算，不能拿旧内容覆盖。
                let _write = super::deep_write_lock()?;
                let conn = db
                    .lock()
                    .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
                let tx = conn.unchecked_transaction()?;
                if !still_active_same(&tx, &active[keep].0.id, &active[keep].0.content)?
                    || !still_active_same(&tx, &active[drop].0.id, &active[drop].0.content)?
                {
                    continue;
                }
                db::update_deep_memory_dedup(
                    &tx,
                    &active[keep].0.id,
                    &merged,
                    kind,
                    support,
                    evidence_at,
                    recalled_at,
                )?;
                db::set_memory_status(
                    &tx,
                    &active[drop].0.id,
                    MemoryStatus::Superseded,
                    Some(&active[keep].0.id),
                )?;
                // 来源链接一起搬过去：否则指向被合并条目的更正找不到 active
                // 目标，会以为「没有链接」而新建重复记忆。关联边同理：留着指向
                // 一条马上要被淘汰的条目，召回扩展就永远够不到它。
                db::move_memory_links(&tx, &active[drop].0.id, &active[keep].0.id)?;
                db::move_memory_relations(&tx, &active[drop].0.id, &active[keep].0.id)?;
                if let Some(v) = &vector {
                    db::upsert_vector(&tx, &active[keep].0.id, &rt.model_key(), v, v.len() as u32)?;
                }
                tx.commit()?;
            }
            active[keep].0.content = merged.clone();
            // 内存里的向量也要跟着换：这一趟后面还会拿它和其他条目比余弦，继续
            // 用旧正文的向量会拿错相似度。embedding 没算成时清空（较于 0），
            // 至少不会把旧向量的相似度当成新正文的。
            active[keep].1 = vector.unwrap_or_default();
            active[keep].0.support_count = support;
            active[keep].0.kind = kind;
            active[keep].0.last_evidence_at = Some(evidence_at);
            active[keep].0.last_recalled_at = recalled_at;
            merged_texts.push(merged);
            dropped.push(active[drop].0.content.clone());
            archived_ids.insert(active[drop].0.id.clone());
            archived.insert(drop);
        }
    }

    // 2) chunk 遗忘：活跃锚点超过寿命（90 天）就归档。锚点 = max(召回, 新证据,
    //    创建)，所以 60–90 天没被召回/新证据的条目会先转冷，90 天归档。
    //    **support_count 不参与**：用户明确否定了「召回次数/支持度决定寿命」，
    //    项目期被频繁召回的条目在项目结束后不该因此多活很久。fact 不按时间淘汰。
    let cutoff = now - CHUNK_FORGET_DAYS * DAY_MS;
    let expired_chunks = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        db::expired_chunks(&conn, cutoff, upgrade_at, MAX_FORGET)?
    };
    for m in expired_chunks {
        if archived_ids.contains(&m.id) {
            continue;
        }
        // 取到期列表和真正归档之间，flush 可能刚给这条加了新证据。
        // 锁内重读并重算锚点，条件不成立就跳过，不能把刚活过来的条目归档。
        let _write = super::deep_write_lock()?;
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        let Some(fresh) = db::get_memory(&conn, &m.id)? else {
            continue;
        };
        let anchor = fresh
            .created_at
            .max(fresh.last_recalled_at.unwrap_or(0))
            .max(fresh.last_evidence_at.unwrap_or(0));
        if fresh.status != MemoryStatus::Active || anchor >= cutoff {
            continue;
        }
        db::set_memory_status(&conn, &m.id, MemoryStatus::Archived, None)?;
        dropped.push(m.content.clone());
    }

    // 3) stale 向量补算（换模型、上次失败留下的）。只取一批，不读全表。
    let stale: Vec<Memory> = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        db::stale_deep_memories(&conn, MAX_REEMBED)?
    };
    for m in stale {
        let Ok(v) = embed_one(http, rt, &m.content).await else {
            continue;
        };
        // 向量算完再复核：flush 可能刚更新了正文和向量，旧正文算出的向量
        // 写进去会让召回永远对不上正文。
        let _write = super::deep_write_lock()?;
        let Ok(conn) = db.lock() else {
            continue;
        };
        let Some(fresh) = db::get_memory(&conn, &m.id)? else {
            continue;
        };
        if fresh.content != m.content || !fresh.embedding_stale {
            continue;
        }
        db::upsert_vector(&conn, &m.id, &rt.model_key(), &v, v.len() as u32)?;
    }

    // 4) 归档/取代超过 30 天：硬删。**没有回收站**，日志里留原文。
    let expired = {
        let conn = db
            .lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))?;
        db::expired_inactive_memories(&conn, now - ARCHIVE_GRACE_DAYS * DAY_MS)?
    };
    for m in expired {
        // 和归档同理：列表可能已经过期。锁内重读，状态或更新时间变了就不删。
        let _write = super::deep_write_lock()?;
        let Ok(conn) = db.lock() else {
            continue;
        };
        let Some(fresh) = db::get_memory(&conn, &m.id)? else {
            continue;
        };
        if fresh.status == MemoryStatus::Active
            || fresh.status != m.status
            || fresh.updated_at != m.updated_at
        {
            continue;
        }
        db::delete_memories(&conn, std::slice::from_ref(&m.id))?;
        gone.push(m.content);
    }

    Ok((merged_texts, dropped, gone))
}

/// 写一条阶段日志。
///
/// 失败**不上报**：日志写不进去不该让做梦整个算失败（真正要紧的写入已经完成了）。
/// 但也不能完全装死——所以这里只是忽略错误，而不是「顺手也写进 note」：
/// 那会让 note 里出现一条和做梦本身无关的噪音。
fn log_phase(db: &Arc<Mutex<Connection>>, now: i64, phase: &str, detail: &DreamDetail) {
    let Ok(conn) = db.lock() else { return };
    let _ = db::record_dream(
        &conn,
        &Dream {
            id: db::new_id(),
            run_at: now,
            phase: phase.to_string(),
            detail: detail.clone(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Tier;

    fn mem(id: &str, content: &str, tier: Tier) -> Memory {
        Memory {
            id: id.into(),
            content: content.into(),
            source_session_id: None,
            source_message_id: None,
            created_at: 0,
            updated_at: 0,
            tier,
            kind: crate::domain::MemoryKind::Chunk,
            status: crate::domain::MemoryStatus::Active,
            promoted_at: None,
            last_recalled_at: None,
            last_evidence_at: None,
            recall_count: 0,
            support_count: 1,
            superseded_by: None,
            embedding_stale: false,
            from_summary: false,
            correction_pending: false,
            hits: 0,
            source_sessions: 0,
            corrected: false,
            from_tools: false,
        }
    }

    /// 去重合并**不得续命**：幸存者只继承两条里更晚的那个时间，绝不写 now。
    ///
    /// 用户 2026-11-11 的原话是「要按照两条重复数据之中距离现在最近的那条算时间，
    /// 不能重置它」。写 now 的话，一条 100 天前说过的重复条目会在每次维护后
    /// 重新活 90 天，永远忘不掉。
    #[test]
    fn dedup_inherits_the_newer_source_time_and_never_now() {
        let now = db::now_ms();
        let old = now - 100 * DAY_MS;
        let newer = now - 20 * DAY_MS;

        let mut older_row = mem("old", "用户在写 Kivai", Tier::Deep);
        older_row.created_at = old;
        older_row.last_evidence_at = Some(old);
        let mut newer_row = mem("new", "用户在写 Kivai 的桌面客户端", Tier::Deep);
        newer_row.created_at = old;
        newer_row.last_evidence_at = Some(newer);
        newer_row.last_recalled_at = Some(newer);

        // 幸存者是「更旧」的那条，但时间要取两条里更晚的。
        let (evidence_at, recalled_at) = dedup_timestamps(&older_row, &newer_row);
        assert_eq!(evidence_at, newer, "证据时间要取两条里更晚的那条");
        assert_eq!(recalled_at, Some(newer), "召回时间同理");
        assert!(evidence_at < now, "合并不是新证据，绝不能写 now");

        // 两边都没有召回记录时也不能凭空造一个。
        assert_eq!(dedup_timestamps(&older_row, &older_row).1, None);
        // 老行没有 last_evidence_at 时退回 created_at。
        let mut legacy = mem("legacy", "老条目", Tier::Deep);
        legacy.created_at = old;
        legacy.last_evidence_at = None;
        assert_eq!(dedup_timestamps(&legacy, &legacy).0, old);
    }

    // ── 写入 / 更正传播（要真库） ──

    fn temp_db() -> Arc<Mutex<Connection>> {
        let p = std::env::temp_dir().join(format!("kivai-dreamtest-{}.db", db::new_id()));
        Arc::new(Mutex::new(db::open(&p).expect("建临时库")))
    }

    /// **同时只能有一次做梦。**
    ///
    /// 去抖挡的是「隔了一小会儿又来一次」，挡不住「两次对话几乎同时结束」——
    /// 那两个做梦会读同一份列表、各算一份计划，后落库的那个是在**过时**的列表上
    /// 做的判断，而维护会合并/删除数据。令牌必须拿不到就放手，而且**用完要还**：
    /// 漏还一次，做梦从此再也不发生，而症状只是「它怎么不记东西了」。
    #[test]
    fn only_one_dream_runs_at_a_time() {
        let first = DreamGuard::acquire().expect("第一次该拿得到");
        assert!(DreamGuard::acquire().is_none(), "第二次必须拿不到（别并发做两个梦）");
        drop(first);
        assert!(DreamGuard::acquire().is_some(), "上一次结束后必须能再拿——不然做梦就死了");
    }


    /// 插一条日常记忆，并直接写上两个确定性信号。
    fn daily_with_signals(
        db: &Arc<Mutex<Connection>>,
        content: &str,
        hits: i64,
        sessions: i64,
    ) -> String {
        let conn = db.lock().unwrap();
        let m = db::insert_memory(&conn, content, None, Tier::Daily, false).unwrap();
        conn.execute(
            "UPDATE memories SET hits = ?2, source_sessions = ?3 WHERE id = ?1",
            rusqlite::params![m.id, hits, sessions],
        )
        .unwrap();
        m.id
    }

    /// **没攒够 30 条就不跑，也不盖时间戳。**
    ///
    /// 这是「梦境一次都没跑成」那个 bug 的回归测试：空跑不该吃去抖窗口，
    /// 下一个触发点还要能再查一次。
    #[tokio::test]
    async fn below_the_trigger_nothing_runs_and_nothing_is_stamped() {
        let db = temp_db();
        daily_with_signals(&db, "只提到过一次", 1, 0);

        let out = dream_if_due(&db, &reqwest::Client::new()).await;

        assert!(!out.ran, "没到 30 条不是「做了梦」");
        assert!(out.detail.error.is_none(), "没到时候不是错误：{:?}", out.detail.error);
        assert!(
            out.note.as_deref().unwrap_or("").contains("还没到时候"),
            "要说清为什么没跑：{:?}",
            out.note
        );

        let conn = db.lock().unwrap();
        assert!(
            db::get_meta(&conn, LAST_ATTEMPT_KEY).unwrap().is_none(),
            "没到时候不许盖时间戳"
        );
        assert!(db::list_dreams(&conn, 10).unwrap().is_empty(), "什么都没做，不该有日志");
    }

    /// 去抖：刚尝试过就不该再跑一轮。
    #[tokio::test]
    async fn a_second_attempt_too_soon_is_skipped() {
        let db = temp_db();
        {
            let conn = db.lock().unwrap();
            for i in 0..PENDING_TRIGGER {
                db::insert_memory(&conn, &format!("日常 {i}"), None, Tier::Daily, false).unwrap();
            }
            db::set_meta(&conn, LAST_ATTEMPT_KEY, &db::now_ms().to_string()).unwrap();
        }
        let out = dream_if_due(&db, &reqwest::Client::new()).await;

        assert!(!out.ran, "30 分钟内不该再做梦");
        assert!(out.note.as_deref().unwrap_or("").contains("刚做过"), "要说清为什么：{:?}", out.note);
        assert!(out.detail.error.is_none(), "跳过不是错误");
    }

    /// **既没有接入点、内置模型也用不了**时什么都不做，而且要说清楚原因。
    ///
    /// 新链路不再依赖聊天模型（`dream_now` 只用 embedding），但 embedding 是硬前提：
    /// 没有它既没法聚类，也没法生成可召回的向量。注意「没配接入点」本身不再是
    /// 停摆理由——内置模型会兜底；这里测的是连内置文件都不在的情况。
    #[tokio::test]
    async fn no_embedding_endpoint_means_nothing_is_promoted() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        {
            let conn = db.lock().unwrap();
            db::insert_memory(&conn, "被反复提到的事实", None, Tier::Daily, false).unwrap();
        }

        let out = dream_now(&db, &reqwest::Client::new(), db::now_ms()).await;

        assert!(!out.ran, "没有 embedding 就等于没做梦");
        assert!(out.detail.error.is_some(), "失败必须有话说，不能静默");
        assert!(
            out.note.as_deref().unwrap_or("").contains("embedding"),
            "{:?}",
            out.note
        );

        let conn = db.lock().unwrap();
        assert_eq!(db::list_memories_by_tier(&conn, Tier::Deep).unwrap().len(), 0);
        let daily = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].content, "被反复提到的事实", "没处理时内容一个字都不能动");
    }

    /// 攒够 30 条就该真的尝试；embedding 完全不可用时这一轮失败，但**触发条件
    /// 本身**已经被验证过（不再被「没有聊天模型」这种旧判据挡住）。
    #[tokio::test]
    async fn thirty_pending_rows_trigger_an_attempt() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        {
            let conn = db.lock().unwrap();
            for i in 0..PENDING_TRIGGER {
                db::insert_memory(&conn, &format!("日常 {i}"), None, Tier::Daily, false).unwrap();
            }
        }

        let out = dream_if_due(&db, &reqwest::Client::new()).await;

        assert!(out.detail.error.as_deref().unwrap_or("").contains("embedding"), "{:?}", out.detail.error);
        assert!(!out.note.as_deref().unwrap_or("").contains("还没到时候"));
    }

    // ── 更正传播 ──

    /// 更正要把旧说法**换掉**，不是把新说法接在后面。
    ///
    /// 这正是原来 `merge_text` 的问题：深度正文会变成「Rust；Python」，
    /// 两边矛盾的内容永远共存。
    #[test]
    fn a_correction_replaces_the_old_wording() {
        let deep = "用户主力语言是 Rust；用户常住杭州";
        let out = replace_source_text(deep, "用户主力语言是 Rust", "用户主力语言是 Python")
            .expect("逐字对得上就该替换");
        assert!(out.contains("Python"));
        assert!(!out.contains("Rust"), "旧说法必须从正文里消失：{out}");
        assert!(out.contains("杭州"), "同一条里的其它事实不能跟着丢");

        // 对不上就不许乱改——交给调用方去重建 / supersede 兜底。
        assert!(replace_source_text(deep, "用户主力语言是 Go", "用户主力语言是 Python").is_none());
        // 空来源不是「匹配到空串」：那会把整段切成两半。
        assert!(replace_source_text(deep, "  ", "x").is_none());
    }

    /// 正文重建：chunk 只留最长一条并截到 80；fact 带两种说法，上限 200。
    #[test]
    fn composed_sources_keep_the_longest_and_respect_the_cap() {
        let chunk = compose_sources(
            &["短".into(), "这是一条更完整的中文表述".into()],
            MemoryKind::Chunk,
        );
        assert_eq!(chunk, "这是一条更完整的中文表述");
        assert!(
            compose_sources(&["长".repeat(120)], MemoryKind::Chunk)
                .chars()
                .count()
                <= MAX_MEMORY_CHARS
        );

        let fact = compose_sources(
            &["用户主力语言是 Rust".into(), "用户在写 Kivai".into()],
            MemoryKind::Fact,
        );
        assert!(fact.contains("Rust") && fact.contains("Kivai"), "{fact}");
    }

    /// ETL 聚簇按 kind 分开：向量完全相同也不许把一条 fact 和一条 chunk 并成一簇。
    #[test]
    fn facts_and_chunks_never_cluster_together() {
        let db = temp_db();
        let conn = db.lock().unwrap();
        let chunk_a = db::insert_memory(&conn, "经历甲", None, Tier::Daily, false).unwrap();
        let fact_a = db::insert_daily_fact(&conn, "事实甲", None, false, &[]).unwrap();
        let chunk_b = db::insert_memory(&conn, "经历乙", None, Tier::Daily, false).unwrap();
        let fact_b = db::insert_daily_fact(&conn, "事实乙", None, false, &[]).unwrap();
        let items = vec![chunk_a, fact_a, chunk_b, fact_b];
        let vectors = vec![
            vec![1.0, 0.0],
            vec![1.0, 0.0],
            vec![1.0, 0.0],
            vec![1.0, 0.0],
        ];

        let groups = group_indices_by_kind(&items, &vectors, 0.84);
        assert_eq!(groups.len(), 2, "两个 kind 各自成一簇：{groups:?}");
        assert_eq!(groups[0].0, MemoryKind::Chunk);
        assert_eq!(groups[0].1, vec![0, 2]);
        assert_eq!(groups[1].0, MemoryKind::Fact);
        assert_eq!(groups[1].1, vec![1, 3]);
    }

    fn dead_runtime() -> embedding::Runtime {
        embedding::Runtime {
            kind: crate::domain::EndpointKind::Local,
            base_url: "http://127.0.0.1:1".into(),
            protocol: crate::domain::Protocol::Ollama,
            model: "test".into(),
            dim: 4,
            api_key: String::new(),
        }
    }

    /// 有来源快照的老路：**原地替换**，不新增深度条目，链接快照也跟着推进。
    #[tokio::test]
    async fn correcting_a_daily_row_rewrites_the_deep_entry_in_place() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let (deep_id, daily_id) = {
            let conn = db.lock().unwrap();
            let deep = db::insert_deep_memory(
                &conn,
                "用户主力语言是 Rust",
                MemoryKind::Chunk,
                None,
                1,
                false,
            )
            .unwrap();
            let daily =
                db::insert_memory(&conn, "用户主力语言是 Rust", None, Tier::Daily, false).unwrap();
            db::insert_memory_link(&conn, &deep.id, &daily.id, "用户主力语言是 Rust").unwrap();
            db::mark_daily_promoted(
                &conn,
                &[(daily.id.clone(), "用户主力语言是 Rust".into())],
                db::now_ms(),
            )
            .unwrap();
            (deep.id, daily.id)
        };
        {
            let conn = db.lock().unwrap();
            assert_eq!(
                db::correct_memory(&conn, &daily_id, "用户主力语言是 Python", false).unwrap(),
                1
            );
        }

        let rt = dead_runtime();
        propagate_corrections(&db, &reqwest::Client::new(), &rt, db::now_ms())
            .await
            .unwrap();

        let conn = db.lock().unwrap();
        let deep = db::get_memory(&conn, &deep_id).unwrap().unwrap();
        assert_eq!(deep.status, MemoryStatus::Active);
        assert_eq!(deep.content, "用户主力语言是 Python");
        assert!(!deep.content.contains("Rust"), "不能退化成追加：{}", deep.content);
        assert_eq!(deep.support_count, 2);
        assert_eq!(
            db::list_memories_by_tier(&conn, Tier::Deep).unwrap().len(),
            1,
            "快照对得上就原地改，不该新建条目"
        );

        let daily = db::get_memory(&conn, &daily_id).unwrap().unwrap();
        assert!(!daily.correction_pending, "传播成功后要清 pending");
        let links = db::linked_deep_sources(&conn, &daily_id).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].0, deep_id);
        assert_eq!(links[0].1.as_deref(), Some("用户主力语言是 Python"));
    }

    /// 老库的链接没有 `source_text`：找不到旧说法可换，就按 C1 兜底——
    /// 旧条目 supersede、新建一条、链接整体搬走。绝不能把新说法追加在旧条目上。
    #[tokio::test]
    async fn a_legacy_link_without_a_snapshot_supersedes_instead_of_appending() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let (old_id, daily_id) = {
            let conn = db.lock().unwrap();
            let deep = db::insert_deep_memory(
                &conn,
                "用户主力语言是 Rust",
                MemoryKind::Chunk,
                None,
                1,
                false,
            )
            .unwrap();
            let daily =
                db::insert_memory(&conn, "用户主力语言是 Rust", None, Tier::Daily, false).unwrap();
            // 模拟升级前的老库：链接里没有来源快照。
            conn.execute(
                "INSERT INTO memory_links (deep_id, daily_id, created_at) VALUES (?1, ?2, 0)",
                rusqlite::params![deep.id, daily.id],
            )
            .unwrap();
            db::mark_daily_promoted(
                &conn,
                &[(daily.id.clone(), "用户主力语言是 Rust".into())],
                db::now_ms(),
            )
            .unwrap();
            (deep.id, daily.id)
        };
        {
            let conn = db.lock().unwrap();
            db::correct_memory(&conn, &daily_id, "用户主力语言是 Python", false).unwrap();
        }

        let rt = dead_runtime();
        propagate_corrections(&db, &reqwest::Client::new(), &rt, db::now_ms())
            .await
            .unwrap();

        let conn = db.lock().unwrap();
        let old = db::get_memory(&conn, &old_id).unwrap().unwrap();
        assert_eq!(old.status, MemoryStatus::Superseded);
        let new_id = old.superseded_by.clone().expect("旧条目要指向新条目");
        let new = db::get_memory(&conn, &new_id).unwrap().unwrap();
        assert_eq!(new.status, MemoryStatus::Active);
        assert_eq!(new.content, "用户主力语言是 Python");
        assert!(!new.content.contains("Rust"), "新条目不该带着旧说法");

        let links = db::linked_deep_sources(&conn, &daily_id).unwrap();
        assert_eq!(
            links,
            vec![(new_id, Some("用户主力语言是 Python".to_string()))],
            "链接要整体搬到新条目上，快照推进到新文"
        );
        assert!(
            db::get_memory(&conn, &daily_id)
                .unwrap()
                .unwrap()
                .promoted_at
                .is_some()
        );
    }

    /// 快照过期（传播前用户又改了一次）：内容对不上就一行都不标，pending 留着。
    #[test]
    fn promotion_is_not_marked_when_the_snapshot_is_stale() {
        let db = temp_db();
        let id = {
            let conn = db.lock().unwrap();
            let m = db::insert_memory(&conn, "旧说法", None, Tier::Daily, false).unwrap();
            db::correct_memory(&conn, &m.id, "新说法", false).unwrap();
            m.id
        };
        let conn = db.lock().unwrap();

        assert_eq!(
            db::mark_daily_promoted(
                &conn,
                &[(id.clone(), "旧说法".into())],
                db::now_ms()
            )
            .unwrap(),
            0
        );
        let m = db::get_memory(&conn, &id).unwrap().unwrap();
        assert!(m.correction_pending, "没标成功就不能把更正清掉");
        assert!(m.promoted_at.is_none());

        assert_eq!(
            db::mark_daily_promoted(&conn, &[(id.clone(), "新说法".into())], db::now_ms())
                .unwrap(),
            1
        );
        assert!(!db::get_memory(&conn, &id)
            .unwrap()
            .unwrap()
            .correction_pending);
    }

    /// 去重合并后链接要跟着幸存者走：否则更正会落到 superseded 条目上，
    /// 传播时以为「没有链接」而新建重复记忆。
    #[test]
    fn merging_deep_entries_carries_the_links_over() {
        let db = temp_db();
        let conn = db.lock().unwrap();
        let keep =
            db::insert_deep_memory(&conn, "被保留的", MemoryKind::Chunk, None, 1, false).unwrap();
        let drop =
            db::insert_deep_memory(&conn, "被合并的", MemoryKind::Chunk, None, 1, false).unwrap();
        let daily = db::insert_memory(&conn, "来源", None, Tier::Daily, false).unwrap();
        db::insert_memory_link(&conn, &drop.id, &daily.id, "来源").unwrap();

        db::move_memory_links(&conn, &drop.id, &keep.id).unwrap();

        assert_eq!(
            db::linked_deep_sources(&conn, &daily.id).unwrap(),
            vec![(keep.id.clone(), Some("来源".to_string()))]
        );
        assert!(
            db::linked_sources_for_deep(&conn, &drop.id).unwrap().is_empty(),
            "旧条目上不能留残链接"
        );
    }

    // ── 面板手动编辑 ──

    /// 已经晋升过：靠 `memory_links` 找到那条 chunk，**原地替换**正文。
    /// id / kind / support / 关系边都不动；日常行保留 `promoted_at`，只清待同步标记。
    #[tokio::test]
    async fn a_manual_edit_of_a_promoted_row_replaces_its_chunk_in_place() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let (deep_id, daily_id) = {
            let conn = db.lock().unwrap();
            let deep = db::insert_deep_memory(
                &conn,
                "用户主力语言是 Rust",
                MemoryKind::Chunk,
                None,
                1,
                false,
            )
            .unwrap();
            let other = db::insert_deep_memory(
                &conn,
                "用户常住杭州",
                MemoryKind::Chunk,
                None,
                1,
                false,
            )
            .unwrap();
            db::insert_related(&conn, &deep.id, &other.id).unwrap();
            let daily =
                db::insert_memory(&conn, "用户主力语言是 Rust", None, Tier::Daily, false).unwrap();
            db::insert_memory_link(&conn, &deep.id, &daily.id, "用户主力语言是 Rust").unwrap();
            db::mark_daily_promoted(
                &conn,
                &[(daily.id.clone(), "用户主力语言是 Rust".into())],
                db::now_ms(),
            )
            .unwrap();
            (deep.id, daily.id)
        };
        {
            let conn = db.lock().unwrap();
            db::update_memory(&conn, &daily_id, "用户主力语言是 Python").unwrap();
        }

        let stats = apply_manual_edits(
            &db,
            &reqwest::Client::new(),
            &dead_runtime(),
            db::now_ms(),
        )
        .await
        .unwrap();
        assert_eq!(stats.applied, 1);

        let conn = db.lock().unwrap();
        let deep = db::get_memory(&conn, &deep_id).unwrap().unwrap();
        assert_eq!(deep.status, MemoryStatus::Active);
        assert_eq!(deep.content, "用户主力语言是 Python");
        assert_eq!(deep.kind, MemoryKind::Chunk);
        assert_eq!(deep.support_count, 1, "手动编辑不涨支持度");
        assert_eq!(
            db::list_memories_by_tier(&conn, Tier::Deep).unwrap().len(),
            2,
            "分支 A 不该新建深度条目"
        );
        let degree: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memory_relations WHERE from_id = ?1 OR to_id = ?1",
                rusqlite::params![deep_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(degree, 1, "关系边必须保留");

        let daily = db::get_memory(&conn, &daily_id).unwrap().unwrap();
        assert!(daily.promoted_at.is_some(), "晋升状态不能被手动同步清掉");
        assert_eq!(db::count_manual_edits(&conn).unwrap(), 0);
        assert_eq!(
            db::linked_deep_sources(&conn, &daily_id).unwrap(),
            vec![(deep_id.clone(), Some("用户主力语言是 Python".to_string()))],
            "链接的来源快照要推进到新说法"
        );
        drop(conn);

        // 同一次编辑只处理一次：没有再改就不会再进手动同步。
        let again = apply_manual_edits(
            &db,
            &reqwest::Client::new(),
            &dead_runtime(),
            db::now_ms(),
        )
        .await
        .unwrap();
        assert_eq!(again.applied, 0);
    }

    /// fact 和 chunk 走同一条手动同步路：原地替换的是**同 kind** 的深度条目，
    /// 不会被降成 chunk，`promoted_at` 也保留。
    #[tokio::test]
    async fn a_manual_edit_of_a_promoted_fact_replaces_its_fact_in_place() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let (deep_id, daily_id) = {
            let conn = db.lock().unwrap();
            let deep = db::insert_deep_memory(
                &conn,
                "用户主力语言是 Rust",
                MemoryKind::Fact,
                None,
                1,
                false,
            )
            .unwrap();
            // 另一条 fact 用来确认不会串改。
            db::insert_deep_memory(&conn, "用户养了一只猫", MemoryKind::Fact, None, 1, false)
                .unwrap();
            let daily = db::insert_daily_fact(
                &conn,
                "用户主力语言是 Rust",
                None,
                false,
                &[],
            )
            .unwrap();
            db::insert_memory_link(&conn, &deep.id, &daily.id, "用户主力语言是 Rust").unwrap();
            db::mark_daily_promoted(
                &conn,
                &[(daily.id.clone(), "用户主力语言是 Rust".into())],
                db::now_ms(),
            )
            .unwrap();
            (deep.id, daily.id)
        };
        {
            let conn = db.lock().unwrap();
            db::update_memory(&conn, &daily_id, "用户主力语言是 Python").unwrap();
        }

        let stats = apply_manual_edits(
            &db,
            &reqwest::Client::new(),
            &dead_runtime(),
            db::now_ms(),
        )
        .await
        .unwrap();
        assert_eq!(stats.applied, 1);

        let conn = db.lock().unwrap();
        let deep = db::get_memory(&conn, &deep_id).unwrap().unwrap();
        assert_eq!(deep.status, MemoryStatus::Active);
        assert_eq!(deep.content, "用户主力语言是 Python");
        assert_eq!(deep.kind, MemoryKind::Fact, "fact 不能被同步成 chunk");
        assert_eq!(
            db::list_memories_by_tier(&conn, Tier::Deep).unwrap().len(),
            2,
            "分支 A 不该新建深度条目"
        );

        let daily = db::get_memory(&conn, &daily_id).unwrap().unwrap();
        assert_eq!(daily.kind, MemoryKind::Fact, "日常行自己的 kind 也不动");
        assert!(daily.promoted_at.is_some(), "晋升状态不能被手动同步清掉");
        assert_eq!(db::count_manual_edits(&conn).unwrap(), 0);
        assert_eq!(
            db::linked_deep_sources(&conn, &daily_id).unwrap(),
            vec![(deep_id, Some("用户主力语言是 Python".to_string()))],
            "链接的来源快照要推进到新说法"
        );
    }

    /// 晋升过、但链接的 chunk 已经没了（被合并/删掉）：当成没晋升，重新走一遍
    /// 增量比对。正文完全一样时直接复用，不再新建一条。
    #[tokio::test]
    async fn a_promoted_row_whose_chunk_is_gone_is_reprocessed_as_an_increment() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let daily_id = {
            let conn = db.lock().unwrap();
            db::insert_deep_memory(
                &conn,
                "用户主力语言是 Rust",
                MemoryKind::Chunk,
                None,
                3,
                false,
            )
            .unwrap();
            let daily =
                db::insert_memory(&conn, "用户主力语言是 Rust", None, Tier::Daily, false).unwrap();
            // 没有链接，但 promoted_at 有值：模拟「晋升后目标没了」。
            db::mark_daily_promoted(
                &conn,
                &[(daily.id.clone(), "用户主力语言是 Rust".into())],
                db::now_ms(),
            )
            .unwrap();
            db::update_memory(&conn, &daily.id, "用户主力语言是 Rust").unwrap();
            daily.id
        };

        let stats = apply_manual_edits(
            &db,
            &reqwest::Client::new(),
            &dead_runtime(),
            db::now_ms(),
        )
        .await
        .unwrap();
        assert_eq!(stats.applied, 1);

        let conn = db.lock().unwrap();
        assert_eq!(
            db::list_memories_by_tier(&conn, Tier::Deep).unwrap().len(),
            1,
            "正文一样就复用，不能凭空多一条"
        );
        assert_eq!(db::count_manual_edits(&conn).unwrap(), 0);
        let links = db::linked_deep_sources(&conn, &daily_id).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].1.as_deref(), Some("用户主力语言是 Rust"));
    }

    /// 没晋升的新增量，正文和某条 chunk 完全一致：复用那条并建立链接。
    #[tokio::test]
    async fn a_new_increment_matching_a_chunk_reuses_it() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let daily_id = {
            let conn = db.lock().unwrap();
            db::insert_deep_memory(
                &conn,
                "用户主力语言是 Rust",
                MemoryKind::Chunk,
                None,
                1,
                false,
            )
            .unwrap();
            let daily =
                db::insert_memory(&conn, "用户主力语言是 Rust", None, Tier::Daily, false).unwrap();
            db::update_memory(&conn, &daily.id, "用户主力语言是 Rust").unwrap();
            daily.id
        };

        let stats = apply_manual_edits(
            &db,
            &reqwest::Client::new(),
            &dead_runtime(),
            db::now_ms(),
        )
        .await
        .unwrap();
        assert_eq!(stats.applied, 1);

        let conn = db.lock().unwrap();
        assert_eq!(db::list_memories_by_tier(&conn, Tier::Deep).unwrap().len(), 1);
        let daily = db::get_memory(&conn, &daily_id).unwrap().unwrap();
        assert!(daily.promoted_at.is_some(), "复用后这条日常就算晋升了");
        assert_eq!(db::count_manual_edits(&conn).unwrap(), 0);
    }

    /// 需要向量才能判重时不猜：embedding 失败就整条留到下一轮，
    /// `manual_edit_at` 绝不能清——清掉就等于把用户这次编辑丢了。
    #[tokio::test]
    async fn a_failed_embedding_keeps_the_manual_marker_for_the_next_dream() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        let daily_id = {
            let conn = db.lock().unwrap();
            db::insert_deep_memory(
                &conn,
                "用户常住杭州",
                MemoryKind::Chunk,
                None,
                1,
                false,
            )
            .unwrap();
            let daily = db::insert_memory(&conn, "用户主力语言是 Rust", None, Tier::Daily, false)
                .unwrap();
            db::update_memory(&conn, &daily.id, "用户主力语言是 Python").unwrap();
            daily.id
        };

        let stats = apply_manual_edits(
            &db,
            &reqwest::Client::new(),
            &dead_runtime(),
            db::now_ms(),
        )
        .await
        .unwrap();
        assert_eq!(stats.applied, 0);
        assert_eq!(stats.ignored.len(), 1, "失败要说出来，不能静默丢");

        let conn = db.lock().unwrap();
        assert_eq!(db::count_manual_edits(&conn).unwrap(), 1, "待办必须留着");
        assert_eq!(
            db::get_memory(&conn, &daily_id)
                .unwrap()
                .unwrap()
                .promoted_at,
            None
        );
    }

    /// 手动编辑是紧急触发：不等 30 条、也不受 30 分钟去抖限制。
    #[tokio::test]
    async fn a_manual_edit_bypasses_the_threshold_and_the_debounce() {
        let _no_builtin = crate::embedding::builtin::force_unavailable();
        let db = temp_db();
        {
            let conn = db.lock().unwrap();
            let daily = db::insert_memory(&conn, "旧说法", None, Tier::Daily, false).unwrap();
            db::update_memory(&conn, &daily.id, "新说法").unwrap();
            // 假装 30 分钟前去抖窗口刚刚落过一次。
            set_meta_i64(&conn, LAST_ATTEMPT_KEY, db::now_ms());
        }

        let out = dream_if_due(&db, &reqwest::Client::new()).await;
        let note = out.note.unwrap_or_default();
        assert!(!note.contains("还没到时候"), "{note}");
        assert!(!note.contains("再等一会儿"), "{note}");
        assert!(note.contains("embedding"), "已经真的尝试过了：{note}");
    }
}
