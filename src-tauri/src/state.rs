//! 应用全局状态。

use crate::error::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// 自动压缩连续失败到这个次数就暂停。
///
/// 只暂停**发送前自动压缩**；手动 `/compress` 和溢出时的强制压缩仍然可用。
/// 上下文已经不可恢复地超出窗口时（比如附件本身就比窗口大），每一轮都试一次
/// 压缩只会白烧服务商额度，这个计数就是止住它的闸。
pub const MAX_AUTO_COMPRESS_FAILURES: usize = 3;

/// 「不支持工具调用」名单按哪条路记。两条路的工具集不一样，能力判定不能互相污染。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolScope {
    /// 深度AI 那一轮（本机 + 自定义 + MCP + 联网 + 媒体）。
    Deep,
    /// 基础对话的联网工具循环（只有 `kivai_web_*`）。
    Web,
    /// 基础对话的媒体工具循环（图像 / 视频）。
    ///
    /// 和联网分开记：只开了联网、没配媒体模型时，联网踩到的 400 不该让媒体工具
    /// 也一起消失——反过来也一样。深度AI 那一轮不按组细分，仍然整轮记在 `Deep`。
    Media,
}

/// 一条正在跑（或在排队）的用户轮次。
///
/// key 是会话 id：同一会话同一时刻只允许一轮，不同会话可以各跑各的。
pub struct ActiveTurn {
    pub turn_id: String,
    pub cancel: CancellationToken,
}

/// 一轮的登记卫兵。析构时按 `(session_id, turn_id)` 删除，避免收尾晚到把
/// 同一会话里更新的一轮误删掉。
pub struct TurnGuard {
    active: Arc<Mutex<HashMap<String, ActiveTurn>>>,
    auto_approve: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub session_id: String,
    pub turn_id: String,
    pub group_key: String,
    pub cancel: CancellationToken,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.active.lock()
            && map
                .get(&self.session_id)
                .is_some_and(|t| t.turn_id == self.turn_id)
        {
            map.remove(&self.session_id);
        }
        // 「本轮全部允许」只活到这一轮结束。删掉整条，下一轮重新建一个 false。
        if let Ok(mut map) = self.auto_approve.lock() {
            map.remove(&self.session_id);
        }
    }
}

/// 可动态调整的用户轮次上限。
///
/// 不能用固定容量的 `Semaphore`：设置里能从 3 调到 2，而调低时**不能打断**已经
/// 在跑的轮次。这里只记当前活跃数，调低后新轮次等到 `active <= limit` 才进。
///
/// 唤醒用 `watch` 的版本号而不是 `Notify`：等待方先 `subscribe` 再检查，
/// 释放发生在「检查完、await 之前」也不会丢通知。
pub struct TurnLimiter {
    active: Mutex<usize>,
    limit: AtomicUsize,
    changed: watch::Sender<u64>,
}

impl TurnLimiter {
    pub fn new(limit: usize) -> Self {
        let (changed, _) = watch::channel(0u64);
        Self {
            active: Mutex::new(0),
            limit: AtomicUsize::new(limit.max(1)),
            changed,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::SeqCst)
    }

    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit.max(1), Ordering::SeqCst);
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn active(&self) -> usize {
        *self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 同组/全局都被挡住时，前面大约还有几轮。
    pub fn ahead(&self) -> usize {
        self.active()
            .saturating_sub(self.limit())
            .saturating_add(1)
            .max(1)
    }

    fn try_acquire_owned(self: &Arc<Self>) -> Option<TurnSlotGuard> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= self.limit() {
            return None;
        }
        *active += 1;
        Some(TurnSlotGuard {
            limiter: Arc::clone(self),
        })
    }

    async fn acquire(self: &Arc<Self>, cancel: &CancellationToken) -> Result<TurnSlotGuard> {
        let mut changed = self.changed.subscribe();
        loop {
            if let Some(guard) = self.try_acquire_owned() {
                // 「刚好有空位」和「用户按了停止」可能同时发生，上面的 select
                // 未必选中取消那条分支。拿到名额后再确认一次：已经停了就还回去，
                // 别让明明停掉的轮次接着跑。
                if cancel.is_cancelled() {
                    drop(guard);
                    return Err(crate::error::KivaiError::Msg("已中断。".into()));
                }
                return Ok(guard);
            }
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(crate::error::KivaiError::Msg("已中断。".into()));
                }
                got = changed.changed() => {
                    if got.is_err() {
                        return Err(crate::error::KivaiError::Msg("轮次上限已经关了。".into()));
                    }
                }
            }
        }
    }
}

/// 一个全局名额。析构时归还并唤醒等待者。
pub struct TurnSlotGuard {
    limiter: Arc<TurnLimiter>,
}

impl Drop for TurnSlotGuard {
    fn drop(&mut self) {
        {
            let mut active = self
                .limiter
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *active = active.saturating_sub(1);
        }
        self.limiter
            .changed
            .send_modify(|v| *v = v.wrapping_add(1));
    }
}

/// 同时持有「本组锁」和「全局名额」。轮次跑完一起放。
pub struct TurnSlot {
    _group: OwnedSemaphorePermit,
    _global: TurnSlotGuard,
}

pub struct AppState {
    /// SQLite 连接。`rusqlite` 是同步的，用 `Mutex` 串行化访问。
    ///
    /// **注意：锁绝不可以跨 `.await` 持有**，否则一个慢查询会卡死整个异步运行时。
    /// 所以所有查询都包在 `with_db` 那种「同步闭包」里，闭包里不许有 await。
    pub db: Arc<Mutex<Connection>>,

    /// 复用同一个 HTTP client：它内部维护连接池，每次新建会白白多做一次 TLS 握手。
    pub http: reqwest::Client,

    /// 正在跑（或排队）的用户轮次，按会话 id 索引。
    ///
    /// 同一会话只允许一轮；不同会话各跑各的。收尾用 [`TurnGuard`] 按
    /// `(session_id, turn_id)` 双键清理。
    pub active_turns: Arc<Mutex<HashMap<String, ActiveTurn>>>,

    /// 全局用户轮次上限。关闭并行时 = 1；开启后按设置动态调整。
    pub turn_limiter: Arc<TurnLimiter>,

    /// 每个有效工作目录一把 `Semaphore(1)`，惰性创建。同组同时只跑一轮。
    pub workspace_slots: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,

    /// 正等着的确认框，按确认框 id 索引。
    ///
    /// 并行后可能同时有几轮各有一个框；`resolve_confirm` 只认自己的 id，
    /// 新的不会再顶掉旧的。
    pub confirm: Mutex<HashMap<String, PendingConfirm>>,

    /// 每条会话这一轮的「本轮全部允许」。只在本轮有效，不落库。
    ///
    /// 按会话存而不是进程级：A 会话点过「全部允许」不能让并行跑的 B 会话也免问。
    pub auto_approve: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,

    /// 数据库文件路径，界面上「打开数据目录」要用
    pub db_path: PathBuf,

    /// 这一轮运行用的媒体根（用户配置值；不可用时已落回默认）。
    ///
    /// 缓存起来是因为每次生成、每次开媒体都要读；不能每次都查库 + 探测目录。
    /// 设置页改完由 [`Self::set_media_root`] 同步，下一次生成就按新位置走。
    media_root: Mutex<PathBuf>,

    /// 已知**不支持工具调用**的模型，键是 `endpointId/model`。
    ///
    /// **按用途分开存**：深度AI 那一轮挂着很多工具，失败可能来自 MCP/扩展动作
    /// 那一层；基础联网只挂两个联网工具。共用一份名单的话，深度AI 踩到的坑会
    /// 让基础联网不再尝试工具循环——而用户定的规矩是「联网只跟联网开关有关」。
    ///
    /// 这个判定很贵：没法事先知道，只能发一轮带 `tools` 的请求、吃到服务商的
    /// 400 才知道。不缓存的话，用户选中一个不支持的模型之后，**每发一条消息**
    /// 都要重跑一遍「请求 → 400 → 提示」，每条都要等一个来回。
    ///
    /// 存在内存里、不落库：它是「这次运行中观察到的」，换个版本可能就不成立了，
    /// 而落库会让一次误判永久留在那儿。
    pub deep_unsupported: Mutex<HashSet<String>>,
    pub web_unsupported: Mutex<HashSet<String>>,
    pub media_unsupported: Mutex<HashSet<String>>,

    /// 已经提醒过「项目技能说明可能写错了」的会话 id。
    ///
    /// 项目靠自己的 `AGENTS.md` 讲技能时，Kivai 不建索引；模型按说明找不到技能
    /// 就把这条文档问题告诉用户。**同一会话只说一次**，否则之后每轮一个同名
    /// 调用都会再刷一遍。只活在内存里：重启后项目文档也该重新读。
    pub skill_docs_warned: Mutex<HashSet<String>>,

    /// 每个会话「发送前自动压缩」连续失败了几次。
    ///
    /// 达 [`MAX_AUTO_COMPRESS_FAILURES`] 就暂停自动压缩，避免不可恢复的超窗
    /// 每轮都白试一次。**只活在内存里**：重启、换模型、改窗口之后都该重新试，
    /// 落库会让一次误判跟着会话走到底。成功压缩一次就清零（见
    /// [`clear_compress_failures`](Self::clear_compress_failures)）。
    /// 哪些失败计数由 `compact::counts_toward_auto_compress_breaker` 决定：
    /// 额度、鉴权、模型不可用、限流不计。
    pub compress_fail_streak: Mutex<HashMap<String, usize>>,

    /// 按会话存的工具加载状态（`kivai_load` 加载过哪些组）。
    ///
    /// 按会话而不是全局：用户在 A 会话里加载了 `ui`，不该让 B 会话的工具数组
    /// 也跟着变。生命周期是「会话内只增不减」，清理只发生在上下文压缩、档位
    /// 变化、权限/工作目录变化和新会话时——**不是每轮重置**，否则 Ollama 的
    /// 前缀缓存每轮都会被工具数组打掉。
    pub tool_activation: Mutex<HashMap<String, Arc<crate::tools::catalog::ActivationState>>>,

    /// 每个会话「读过哪些文件」。
    ///
    /// 两处用途：`kivai_read_file` 的同参数重复读取去重，和压缩后把最近读过的
    /// 文件内容重新摆进 system。按会话存、跨轮存在，**只在内存里**。
    ///
    /// 压缩/时间清理时条目只标成 stale（正文留着重新摆），删会话、清空消息才
    /// 整份丢掉——见 [`crate::tools::read_state::ReadState`]。
    pub read_state: Mutex<HashMap<String, Arc<crate::tools::read_state::ReadState>>>,

    /// 每个会话有没有读过扩展文档（`kivai_extension_doc`）。
    ///
    /// 写扩展包前的硬闸：没读过就拒写，防止弱模型凭印象编清单。按会话存，
    /// 清空时机和工具加载状态一致（改档/改目录/压缩/新会话），因为文档可能
    /// 已经被压缩挤出上下文。
    pub extension_docs_read: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,

    /// 搜过/抓过的网页。15 分钟、200 条，进程内。
    ///
    /// 放全局而不是每一轮 new 一个：用户连着追问同一件事时，第二次不该再发一遍
    /// 网络请求。缓存本身带过期时间，不会让旧价格一直留着。
    pub web_cache: Arc<Mutex<crate::web::cache::WebCache>>,

    /// 当前打开着窗口的扩展 id。`requires_window` 的动作靠它决定能不能给模型。
    ///
    /// 放在 AppState 而不是每一轮里：窗口是用户开着的，跨轮存在；一轮结束时
    /// 关掉窗口状态会让下一轮突然少掉动作。
    pub extension_windows: crate::deep::extension::WindowRegistry,

    /// 打开着的工具窗口（宿主页登记）。按窗口 label 索引。
    pub extension_hosts: crate::deep::extension::host::HostRegistry,

    /// UI 发起、正等用户点确认的动作。token 单次有效，五分钟作废。
    pub extension_ui_pending: crate::deep::extension::host::PendingRegistry,

    /// 确认策略：用户授权过、当前真正生效的自动放行范围。
    ///
    /// 由扩展加载/插件开关/授权命令重算（`deep::extension::policy`）。
    /// `FrontendConfirmer::ask` 在发确认事件之前先查这里。
    pub extension_policy: crate::deep::extension::policy::PolicyRegistry,

    /// 后台命令（`kivai_run_command` 的 `background` 那一档）。
    ///
    /// 放在全局而不是某一轮里：任务要活过发起它的那一轮，下一轮还能取输出/停掉。
    /// Kivai 退出时由 `lib.rs` 的退出钩子统一杀干净。
    pub commands: crate::deep::background::CommandRegistry,

    /// 终端里的那些 shell（ConPTY 会话）。
    ///
    /// 放在全局而不是某个内嵌进程里：进程被关、深度AI 关掉、整个应用退出的
    /// 时候，都得从同一张表里把它们捞出来杀干净。形状见 `terminal` 模块。
    pub terminals: crate::terminal::TerminalRegistry,

    /// 浏览器工具：每个浏览器进程一张表（标签页、各自的原生 webview）。
    ///
    /// 和终端同一类东西：关进程、关深度AI、退出应用时都得从同一张表里把
    /// webview 销毁干净。它也是模型读页面的那个 [`crate::tools::PageSource`]——
    /// 只有用户这一轮明确要求看页面时才会被递进去（见 `deep::tools::page`）。
    pub browsers: crate::browser::BrowserRegistry,

    /// 语音输入：当前录音状态 + 缓存的识别会话。
    ///
    /// 录音只存在这里的内存里，不落盘；识别引擎缓存按「扩展 id + 清单哈希」
    /// 分开，清单改了就重载。没有可用插件时状态照常生成，只是 `available=false`。
    pub voice: crate::voice::VoiceManager,

    /// 本地文字识别：模型来自带 `ocr` 块的普通扩展插件，会话缓存在这里。
    pub ocr: crate::ocr::OcrManager,

    /// 配音：本地配音引擎缓存（每轮对话现建 `SpeechHub` 统一云端与本地提供方）。
    pub speech: Arc<crate::speech::SpeechManager>,

    /// 子 Agent 的全局并发闸门：同一时刻最多两条子 Agent 在跑。
    ///
    /// 用户 2026-11-14 定的数。放在应用级而不是每一轮里：子 Agent 可能在这个
    /// 主对话结束之后还在后台跑，并发上限不能跟着某一轮走。
    pub subagent_runs: Arc<tokio::sync::Semaphore>,

    /// 每个子 Agent 定义自己的闸门：同一个定义同一时刻只跑一次。
    ///
    /// 按定义 id 建 `Semaphore(1)`，第一次用到时创建。这样「代码审查」不会
    /// 同时开两份，而它和「资料整理」可以并行（仍然受全局 2 限制）。
    pub subagent_definition_runs:
        Arc<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>>,

    /// 正在「自动续聊」的主会话，键是父会话 id。
    ///
    /// 子 Agent 完成后会往父会话里回灌一条通知，再替主对话开一轮；同一个会话
    /// 同一时刻只许有一条续聊（否则两条流会往同一个会话里交错写消息）。
    /// 用户在这期间发了新消息时，由 [`AppState::cancel_subagent_continue`] 把
    /// 这条续聊取消掉——用户开口永远优先。
    pub subagent_continue: Arc<Mutex<HashMap<String, CancellationToken>>>,

    /// 正在后台跑的子 Agent，键是运行 id（不是子会话 id：排队时还没有会话）。
    ///
    /// 界面靠这张表列出「运行中」并提供停止；额外带父会话和名字，是为了让界面
    /// 在**还没建出子会话**时也能看见并停掉这次运行。
    pub subagent_background: Arc<Mutex<HashMap<String, BackgroundRun>>>,

    /// 外部任务中转。任务库、端口、令牌都在里面；HTTP 监听只在插件开着时存在。
    ///
    /// 它不是「子 Agent」：池子里的 Worker 是别的 Agent 应用，Kivai 只派活、
    /// 收结果，不管对方的权限和执行。
    pub relay: crate::relay::RelayManager,
}

/// 一条正在后台跑的子 Agent，界面看得见的那部分。`startedAt` 给界面算时长。
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundRunInfo {
    pub id: String,
    pub parent_session_id: String,
    pub definition_id: String,
    pub name: String,
    /// 这次派活对应计划里的哪一步（模型传了 `step_id` 时才有）。
    pub plan_step_id: Option<String>,
    pub started_at: i64,
}

/// 表里存的那一项：给界面的那半 + 取消令牌。
pub struct BackgroundRun {
    pub info: BackgroundRunInfo,
    pub cancel: CancellationToken,
}

/// 一条后台运行的登记。析构时把自己从表里撤掉——任务跑完、失败、被取消，
/// 三条路最后都会丢掉它，调用方不用记着收尾。
pub struct BackgroundRunGuard {
    map: Arc<Mutex<HashMap<String, BackgroundRun>>>,
    id: String,
}

impl Drop for BackgroundRunGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.map.lock() {
            map.remove(&self.id);
        }
    }
}

/// 一条自动续聊的占位。析构时把自己从表里撤掉——续聊走的每条路径最后都会
/// 丢掉它，不需要调用方记着收尾。
pub struct SubagentContinueGuard {
    map: Arc<Mutex<HashMap<String, CancellationToken>>>,
    session_id: String,
}

impl Drop for SubagentContinueGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.map.lock() {
            map.remove(&self.session_id);
        }
    }
}

/// 用户在确认框上点了什么。
///
/// 五个变体，**没有「没等到」那一档**：「用户走了，框还挂着」不是一个决定，它是
/// **没等到**，由等的这一边（超时、取消、信道路由断了）判成拒绝。放进来的话，
/// 迟早有人写出「没等到 → 那就允许吧」，而那是这道闸门唯一不能有的分支。
///
/// 名字就是前端 `confirm_tool` 发过来的字符串（`types.ts` 里那个联合类型），
/// 拼错一个字母的话 serde 会拒掉整条命令，而症状是「点了允许，框不动，
/// 过五分钟超时才结束」——所以五种拼法在测试里逐个钉死。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    /// 允许这一次
    Allow,
    /// 本轮都允许这一类（哪一类由 `deep::commands::FrontendConfirmer` 记账）
    AllowRound,
    /// **本轮全部允许**：这一轮剩下的工具调用都不再问，包括终端和界面操作。
    ///
    /// 2026-10-21 用户要求加的。它比 [`Verdict::AllowRound`] 宽：那一个只放行
    /// `Ask::grant` 给出的范围，这一个直接置上 `AppState::auto_approve`，
    /// 后续 `FrontendConfirmer::ask` 连事件都不发。**只在本轮有效**，下一句消息
    /// 开头由 `send_message_deep` 重置；用户也可以中途收回。
    AllowAllRound,
    /// 总是允许——跨轮，规则写进 `mcp.json` 的 `permissions.allow`。
    ///
    /// 只有 [`Ask::persist`](crate::deep::confirm::Ask::persist) 有值的工具才给
    /// 这个按钮（本版是 MCP 工具）。别的工具收到它时按「允许这一次」处理：
    /// 前端不画按钮，但**后端不能假设前端永远不发送**。
    AllowAlways,
    /// 拒绝
    Deny,
}

/// 一个正等着的确认框：它的 id，和一条把用户的选择送回去的管道。
///
/// `tx` 只可能被用掉一次，`oneshot` 正好管这件事；拿不到回应时（发送端被丢掉）
/// 等的这一边会看到 `Err`，那就是「没等到」。
pub struct PendingConfirm {
    tx: oneshot::Sender<Verdict>,
}

/// `kivai_tool_result` 的读取口：一条会话、一份数据库连接。
///
/// 会话 id 是构造时钉死的，工具传进来的只有句柄——它没有办法拿别的会话的归档。
/// `allow_deep == false`（基础路径）在这里再挡一次本机工具的结果，和回放用的是
/// 同一个判据（`tool_replay::read_archived`）。
struct SessionArchives {
    db: Arc<Mutex<Connection>>,
    data_dir: PathBuf,
    session_id: String,
    allow_deep: bool,
}

impl crate::tools::ArchiveAccess for SessionArchives {
    fn read(
        &self,
        archive_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::tool_replay::ArchivedResult>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| crate::error::KivaiError::Msg("数据库锁被破坏了".into()))?;
        crate::tool_replay::read_archived(
            &conn,
            &self.data_dir,
            &self.session_id,
            self.allow_deep,
            archive_id,
            offset,
            limit,
        )
    }
}

impl AppState {
    pub fn new(db_path: PathBuf) -> Result<Self> {
        let conn = crate::db::open(&db_path)?;
        // 上一次进程留下的 running 不可能还在跑：它们当时有没有产生副作用
        // 已经无法确认，一律按 unknown 处理，禁止自动重试。
        crate::ops::sweep_running(&conn)?;
        crate::ops::sweep_old(&conn)?;
        // 「仅本次运行」的策略授权只活到进程退出：上一轮运行留下的要清掉，
        // 否则用户以为只授权了一次，重启后还在放行。
        crate::deep::extension::policy::clear_session_grants(&conn)?;
        // 能力授权同一档：选了「仅本次运行」的，重启后必须重新授权。
        crate::deep::extension::capability::clear_session_grants(&conn)?;
        let data_dir = db_path.parent().unwrap_or_else(|| std::path::Path::new("."));
        // 工具归档的兜底清理：会话/锚点已经不在的、会话 30 天没动静的、
        // 超过保留期的原始结果文件。正常删除路径已经显式清过，这里接老版本和
        // 漏网的行和文件；失败不阻止启动。
        match crate::db::cleanup_tool_archives_full(&conn) {
            Ok(out) => {
                if !out.remove_files.is_empty() {
                    crate::tools::archive::remove_result_files(data_dir, &out.remove_files);
                }
            }
            Err(e) => eprintln!("[归档] 启动清理失败：{e}"),
        }
        // 磁盘文件已经丢了的索引按「已清理」标记；再把剩下有效的路径交给磁盘
        // 清扫，删掉没有索引引用的孤儿文件和原子写残留的临时文件。
        match crate::db::active_tool_result_files(&conn) {
            Ok(rows) => {
                let mut live = std::collections::HashSet::new();
                let mut missing = Vec::new();
                for (archive_id, rel_path) in rows {
                    let exists = crate::tools::archive::resolve_result_path(data_dir, &rel_path)
                        .is_some_and(|p| p.is_file());
                    if exists {
                        live.insert(rel_path);
                    } else {
                        missing.push(archive_id);
                    }
                }
                if !missing.is_empty()
                    && let Err(e) = crate::db::mark_tool_result_files_evicted(&conn, &missing)
                {
                    eprintln!("[归档] 缺失原始结果文件标记失败：{e}");
                }
                if let Err(e) = crate::tools::archive::sweep_result_files(
                    data_dir,
                    &live,
                    crate::db::now_ms(),
                ) {
                    eprintln!("[归档] 启动清扫原始结果文件失败：{e}");
                }
            }
            Err(e) => eprintln!("[归档] 读取原始结果文件索引失败：{e}"),
        }
        let extension_policy = crate::deep::extension::policy::PolicyRegistry::new();
        extension_policy.load_paused(&conn);
        // 生成用的 client：只限连接阶段，不设整体超时（理由见 provider::chat_client）
        let http = crate::provider::chat_client();
        // 中转库和 `kivai.db` 放在同一个数据目录下，但分开两个文件（理由见 relay::db）。
        // 上次加了音频附件但没发出去就关了程序：没入库的暂存文件在这里清掉。
        if let Err(e) = crate::db::sweep_audio_store(&conn, &crate::attachment::audio_store_dir(data_dir)) {
            eprintln!("[音频] 启动清理暂存文件失败：{e}");
        }
        // 扩展是全局的：旧版本按工作目录扫描，升级后要把那些包复制进全局扩展目录，
        // 否则它们会「原地消失」。只复制、不删原目录；失败只记一笔，不拦启动。
        let extensions_root = crate::deep::extension::runtime::user_extensions_dir(data_dir);
        let mut legacy_roots: Vec<std::path::PathBuf> = Vec::new();
        if let Some(raw) = crate::deep::settings::workspace_raw(&conn) {
            legacy_roots.push(std::path::PathBuf::from(raw));
        }
        for archived in [false, true] {
            if let Ok(projects) = crate::deep::project::list(&conn, archived) {
                legacy_roots.extend(projects.into_iter().map(|p| std::path::PathBuf::from(p.path)));
            }
        }
        for note in crate::deep::extension::runtime::migrate_workspace_packages(
            &conn,
            &extensions_root,
            &legacy_roots,
        ) {
            eprintln!("[扩展] {note}");
        }
        // 中转库/配置坏掉不再阻止应用启动：内部会备份重建或降级到内存库，
        // 原因通过 RelayInfo.degraded 交给界面显示。
        let relay = crate::relay::RelayManager::open(data_dir);

        // 媒体保存位置：用户配置的根不可用（盘拔了、目录被删）时落回内置默认，
        // 下面 `prepare_media_root` 会把新目录建出来。旧版布局
        // `media/<会话 id>/...` 在这里一次性清掉——图片 BLOB 由建表迁移清。
        let default_media_root = db_path
            .parent()
            .map(|p| p.join("media"))
            .unwrap_or_else(|| std::path::PathBuf::from("media"));
        let configured_media_root =
            crate::media::settings::media_root(&conn)?.unwrap_or_else(|| default_media_root.clone());
        let media_root = match crate::media::storage::prepare_media_root(
            &configured_media_root,
            &default_media_root,
        ) {
            Ok((root, note)) => {
                if let Some(note) = note {
                    eprintln!(
                        "[媒体] 配置的位置「{}」不可用（{}），这次运行改用「{}」。",
                        note.requested,
                        note.reason,
                        root.display()
                    );
                }
                root
            }
            Err(e) => {
                eprintln!("[媒体] 媒体目录都不可用：{e}");
                default_media_root.clone()
            }
        };
        crate::media::storage::remove_legacy_layout(&default_media_root);

        let state = Self {
            db: Arc::new(Mutex::new(conn)),
            http,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            turn_limiter: Arc::new(TurnLimiter::new(1)),
            workspace_slots: Arc::new(Mutex::new(HashMap::new())),
            confirm: Mutex::new(HashMap::new()),
            auto_approve: Arc::new(Mutex::new(HashMap::new())),
            db_path,
            media_root: Mutex::new(media_root),
            deep_unsupported: Mutex::new(HashSet::new()),
            web_unsupported: Mutex::new(HashSet::new()),
            media_unsupported: Mutex::new(HashSet::new()),
            skill_docs_warned: Mutex::new(HashSet::new()),
            compress_fail_streak: Mutex::new(HashMap::new()),
            tool_activation: Mutex::new(HashMap::new()),
            read_state: Mutex::new(HashMap::new()),
            extension_docs_read: Mutex::new(HashMap::new()),
            web_cache: Arc::new(Mutex::new(crate::web::cache::WebCache::default())),
            extension_windows: crate::deep::extension::WindowRegistry::new(),
            extension_hosts: crate::deep::extension::host::HostRegistry::new(),
            extension_ui_pending: crate::deep::extension::host::PendingRegistry::new(),
            extension_policy,
            commands: crate::deep::background::CommandRegistry::new(),
            terminals: crate::terminal::TerminalRegistry::default(),
            browsers: crate::browser::BrowserRegistry::default(),
            voice: crate::voice::VoiceManager::default(),
            ocr: crate::ocr::OcrManager::default(),
            speech: Arc::new(crate::speech::SpeechManager::default()),
            subagent_runs: Arc::new(tokio::sync::Semaphore::new(2)),
            subagent_definition_runs: Arc::new(Mutex::new(HashMap::new())),
            subagent_continue: Arc::new(Mutex::new(HashMap::new())),
            subagent_background: Arc::new(Mutex::new(HashMap::new())),
            relay,
        };
        // 启动时按库里存的开关/上限同步一次；这里失败不阻止应用启动（默认上限 1
        // 就是今天的单轮行为），设置页读状态时会再报错。
        let _ = state.sync_turn_limit();
        Ok(state)
    }

    /// 记下「这个模型不支持工具调用」。
    ///
    /// key 是 `endpoint_id/model`，不是显示名：接入点的名字用户随时能改，模型名也可能
    /// 在两个接入点上重复（同一个模型挂在两处很常见），拿显示名当键会让「A 家的某某模型
    /// 不支持」变成「所有叫这个名字的都不支持」。
    ///
    /// **只活在这次运行的内存里**，不落库。理由：这是一次观察的结果，服务商那边升级一下
    /// 就不成立了；落库会让一次误判永久留在那儿，而且用户没有任何办法清掉它。
    /// 翻成给人看的名字是在 `deep::commands::snapshot` 里做的（那里能读库查到接入点名）。
    pub fn mark_unsupported(&self, scope: ToolScope, endpoint_id: &str, model: &str) {
        if let Ok(mut s) = self.scope_set(scope).lock() {
            s.insert(format!("{endpoint_id}/{model}"));
        }
    }

    /// 这个会话是不是还没提醒过「项目技能说明可能写错了」。
    ///
    /// 第一次调用返回 `true` 并记下会话；之后再调用都是 `false`。
    pub fn warn_skill_docs_once(&self, session_id: &str) -> bool {
        self.skill_docs_warned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_string())
    }

    /// 这个会话「发送前自动压缩」连续失败了几次。
    pub fn compress_failures(&self, session_id: &str) -> usize {
        self.compress_fail_streak
            .lock()
            .map(|m| m.get(session_id).copied().unwrap_or(0))
            .unwrap_or_else(|poisoned| poisoned.into_inner().get(session_id).copied().unwrap_or(0))
    }

    /// 记一次自动压缩失败，返回累计次数。
    ///
    /// 取消不算失败：用户按 Esc 说明这次压缩没跑完，不是压缩本身有问题，
    /// 算进去会把一个手快的人误判成「压缩坏了」。
    pub fn note_compress_failure(&self, session_id: &str) -> usize {
        let mut map = self
            .compress_fail_streak
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let n = map.entry(session_id.to_string()).or_insert(0);
        *n += 1;
        *n
    }

    /// 压缩成功（或清空摘要、换模型/窗口）：连续失败计数清零。
    pub fn clear_compress_failures(&self, session_id: &str) {
        match self.compress_fail_streak.lock() {
            Ok(mut m) => {
                m.remove(session_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(session_id);
            }
        }
    }

    /// 这个模型是不是已经在「不支持工具调用」名单里。
    ///
    /// 基础联网和深度AI **各读各的名单**：联网开关开着时基础对话会先试工具循环，
    /// 只有它自己踩过 400 才退回预检索；深度AI 的失败不影响它。
    /// 键的形状和 [`mark_unsupported`] 一致（`endpoint_id/model`）。
    pub fn is_unsupported(&self, scope: ToolScope, endpoint_id: &str, model: &str) -> bool {
        self.scope_set(scope)
            .lock()
            .map(|s| s.contains(&format!("{endpoint_id}/{model}")))
            .unwrap_or(false)
    }

    /// 已知不支持工具调用的模型（`endpoint_id/model`，排好序）。
    ///
    /// 只读深度AI 那一份：设置界面上的「不支持工具调用」提示讲的是深度AI，
    /// 基础联网自己的降级不显示。
    pub fn unsupported_models(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .deep_unsupported
            .lock()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// 这个会话的工具加载状态。没有就建一个空的。
    ///
    /// 拿的是 `Arc`：`ToolSet` 和后台的 agent 循环各持一份，`kivai_load` 改了之后
    /// 下一轮 `specs()` 立刻能看到，不需要回写 `AppState`。
    pub fn tool_activation(&self, session_id: &str) -> Arc<crate::tools::catalog::ActivationState> {
        let mut map = match self.tool_activation.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(map.entry(session_id.to_string()).or_default())
    }

    /// 这个会话的读取状态。第一次用到时创建，之后同一份 `Arc` 一直复用。
    pub fn read_state(&self, session_id: &str) -> Arc<crate::tools::read_state::ReadState> {
        let mut map = match self.read_state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(map.entry(session_id.to_string()).or_default())
    }

    /// 会话删了、消息清空了：读过的文件记录整份丢掉。
    ///
    /// 压缩**不走这里**——压缩后还要用这些正文重新摆进 system，调用方用
    /// [`crate::tools::read_state::ReadState::mark_all_stale`]。
    pub fn forget_read_state(&self, session_id: &str) {
        match self.read_state.lock() {
            Ok(mut g) => {
                g.remove(session_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(session_id);
            }
        }
    }

    /// 会话没了，把它的加载状态一起丢掉。
    pub fn forget_tool_activation(&self, session_id: &str) {
        match self.tool_activation.lock() {
            Ok(mut g) => {
                g.remove(session_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(session_id);
            }
        }
        // 压缩/清空/删会话：扩展文档可能已经被挤出上下文，硬闸重新上锁。
        self.forget_extension_docs_read(session_id);
    }

    /// 权限档/工作目录/工具配置变了：所有会话下次重新判断档位。
    ///
    /// 只清「哪些组加载过」，不清 `deferred` 标记——`prepare` 会在下一轮按新配置
    /// 重新算；档位本身变了的话它自己会清。
    pub fn clear_tool_activation(&self) {
        match self.tool_activation.lock() {
            Ok(mut g) => g.clear(),
            Err(poisoned) => poisoned.into_inner().clear(),
        }
        // 档位/目录/开关变了：扩展文档的「读过」标记也作废。调用点里既有权限档
        // 切换，也有接入点变更——后者虽然不改变扩展格式，多读一次文档没有代价，
        // 漏清一次的代价是硬闸被一个过期标记放行。
        self.clear_extension_docs_read();
    }

    /// 这个会话「读过扩展文档」的标记。和 `Workspace` 共用同一个 `Arc`：
    /// `kivai_extension_doc` 读过就置真，写扩展包前的硬闸读它。
    pub fn extension_docs_flag(&self, session_id: &str) -> Arc<std::sync::atomic::AtomicBool> {
        let mut map = match self.extension_docs_read.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(
            map.entry(session_id.to_string())
                .or_insert_with(|| Arc::new(std::sync::atomic::AtomicBool::new(false))),
        )
    }

    /// 会话没了/清空了：它的文档标记也丢掉。
    pub fn forget_extension_docs_read(&self, session_id: &str) {
        match self.extension_docs_read.lock() {
            Ok(mut g) => {
                g.remove(session_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(session_id);
            }
        }
    }

    /// 权限档/工作目录/压缩：所有会话的文档标记作废。
    ///
    /// 压缩是单会话的，调用方用 [`Self::forget_extension_docs_read`]；这里给
    /// 「判据可能整体变了」的那几处设置命令用。
    pub fn clear_extension_docs_read(&self) {
        match self.extension_docs_read.lock() {
            Ok(mut g) => g.clear(),
            Err(poisoned) => poisoned.into_inner().clear(),
        }
    }

    fn scope_set(&self, scope: ToolScope) -> &Mutex<HashSet<String>> {
        match scope {
            ToolScope::Deep => &self.deep_unsupported,
            ToolScope::Web => &self.web_unsupported,
            ToolScope::Media => &self.media_unsupported,
        }
    }

    /// 内置默认媒体目录：数据库旁边的 `media/`。
    ///
    /// 不放到临时目录：用户要在聊天里长期点开它，重开应用、重启电脑之后也该还在。
    /// 用户没改设置、或者配置的位置不可用时都落在这里。
    pub fn default_media_root(&self) -> PathBuf {
        match self.db_path.parent() {
            Some(p) => p.join("media"),
            None => PathBuf::from("media"),
        }
    }

    /// 当前生效的媒体根（设置里配的位置；不可用时是内置默认目录）。
    ///
    /// 图片、视频、音频都在它下面各建一个子目录，再按会话 id 分一层。
    pub fn media_root(&self) -> PathBuf {
        match self.media_root.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// 设置页保存新位置之后同步缓存。路径已经由 `storage::check_new_root` 验证过。
    pub fn set_media_root(&self, path: PathBuf) {
        match self.media_root.lock() {
            Ok(mut guard) => *guard = path,
            Err(poisoned) => *poisoned.into_inner() = path,
        }
    }

    /// 全局扩展目录：应用数据目录下的 `extensions/`，和 `kivai.db` 同级。
    /// 用户写的工具/插件都装在这里，所有项目、所有会话共用。
    pub fn extensions_root(&self) -> PathBuf {
        match self.db_path.parent() {
            Some(p) => crate::deep::extension::runtime::user_extensions_dir(p),
            None => std::path::PathBuf::from("extensions"),
        }
    }

    /// 全局技能根：应用数据目录下的 `skills/`，和 `kivai.db` 同级。
    ///
    /// 项目技能在项目目录里；这一处是跨项目通用的那部分。目录不存在时
    /// 发现层按空处理，写第一条全局技能时再建。
    pub fn skills_root(&self) -> PathBuf {
        match self.db_path.parent() {
            Some(p) => p.join("skills"),
            None => PathBuf::from("skills"),
        }
    }

    /// 应用数据目录：`kivai.db` 所在的那一层。
    pub fn data_dir(&self) -> PathBuf {
        match self.db_path.parent() {
            Some(p) => p.to_path_buf(),
            None => PathBuf::from("."),
        }
    }

    /// 音频附件的暂存/存放目录（数据目录下的 `attachment-audio/`）。
    pub fn attachment_audio_dir(&self) -> PathBuf {
        crate::attachment::audio_store_dir(&self.data_dir())
    }

    /// 拿数据库锁跑一段同步逻辑。
    pub fn with_db<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self
            .db
            .lock()
            .map_err(|_| crate::error::KivaiError::Msg("数据库锁被破坏了".into()))?;
        f(&conn)
    }

    /// 给 `kivai_tool_result` 的读取口。会话 id 和不看哪几层来源都钉死在这里，
    /// 工具只能按句柄取——它没有参数能指定别的会话。
    pub fn archives(
        &self,
        session_id: &str,
        allow_deep: bool,
    ) -> Arc<dyn crate::tools::ArchiveAccess> {
        Arc::new(SessionArchives {
            db: self.db.clone(),
            data_dir: self.data_dir(),
            session_id: session_id.to_string(),
            allow_deep,
        })
    }

    /// 登记一轮用户生成，返回取消令牌和收尾卫兵。
    ///
    /// 同一会话已有轮次时**拒绝**，不像以前那样取消旧一轮——并行后两条流往
    /// 同一个会话里交错写消息是不可接受的。卫兵要一直活到这一轮结束。
    pub fn begin_generation(&self, session_id: &str, group_key: &str) -> Result<TurnGuard> {
        let turn_id = crate::db::new_id();
        let token = CancellationToken::new();
        {
            let mut map = self
                .active_turns
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if map.contains_key(session_id) {
                return crate::error::fail("这条会话正在生成，等它结束或先按停止。");
            }
            map.insert(
                session_id.to_string(),
                ActiveTurn {
                    turn_id: turn_id.clone(),
                    cancel: token.clone(),
                },
            );
        }
        // 新一轮从逐次确认开始；上一轮的「本轮全部允许」不能漏进来。
        self.reset_auto_approve(session_id);
        Ok(TurnGuard {
            active: self.active_turns.clone(),
            auto_approve: self.auto_approve.clone(),
            session_id: session_id.to_string(),
            turn_id,
            group_key: group_key.to_string(),
            cancel: token,
        })
    }

    /// 这条会话正在跑的那一轮的取消令牌。
    pub fn turn_cancel(&self, session_id: &str) -> Option<CancellationToken> {
        self.active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|t| t.cancel.clone())
    }

    /// 有效工作目录对应的组锁。第一次用到时创建。
    fn workspace_slot(&self, group_key: &str) -> Arc<Semaphore> {
        let mut map = self
            .workspace_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(group_key.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(1))),
        )
    }

    /// 立刻拿到「组锁 + 全局名额」。拿不到（任一被占）就返回 `None`，
    /// 一点等待都不做——调用方据此决定要不要先发「排队中」。
    pub fn try_turn_slot(&self, group_key: &str) -> Option<TurnSlot> {
        let group = self.workspace_slot(group_key);
        let permit = group.try_acquire_owned().ok()?;
        let global = self.turn_limiter.try_acquire_owned()?;
        Some(TurnSlot {
            _group: permit,
            _global: global,
        })
    }

    /// 等到「组锁 + 全局名额」。等待期间按停止可退出。
    ///
    /// 顺序固定为**先组锁、后全局名额**：持有全局名额的轮次一定已经持有自己的
    /// 组锁，不会形成环。
    pub async fn acquire_turn_slot(
        &self,
        group_key: &str,
        cancel: &CancellationToken,
    ) -> Result<TurnSlot> {
        let group = self.workspace_slot(group_key);
        let permit = tokio::select! {
            got = group.acquire_owned() => got.map_err(|_| {
                crate::error::KivaiError::Msg("工作目录的分组锁已经关了。".into())
            })?,
            _ = cancel.cancelled() => {
                return Err(crate::error::KivaiError::Msg("已中断。".into()));
            }
        };
        let global = self.turn_limiter.acquire(cancel).await?;
        Ok(TurnSlot {
            _group: permit,
            _global: global,
        })
    }

    /// 排队中前面大约还有几轮，给界面提示用。至少 1。
    pub fn queue_ahead(&self, group_key: &str) -> usize {
        if self.workspace_slot(group_key).available_permits() == 0 {
            1
        } else {
            self.turn_limiter.ahead()
        }
    }

    /// 按库里的设置重新算生效上限。深度AI 关着 / 并行开关关着时是 1。
    ///
    /// 调低不会打断已经在跑的轮次；`TurnLimiter` 只限制新轮次进场。
    pub fn sync_turn_limit(&self) -> Result<()> {
        let limit = self.with_db(|conn| {
            Ok(crate::deep::settings::effective_parallel_limit(conn))
        })?;
        self.turn_limiter.set_limit(limit);
        Ok(())
    }

    /// 认领一次「自动续聊」。
    ///
    /// 返回 `None` = 这个会话已经有一条续聊在跑，这一条不再开（等它跑完，
    /// 回灌的消息已经在历史里，不会丢）。拿到令牌后要一直持有返回的卫兵：
    /// 它析构时把自己从表里撤掉，下一条续聊才能进来。
    ///
    /// 这里**不碰** [`AppState::begin_generation`]：那个槽位是用户那一轮的，
    /// 续聊用别人的令牌会把另一个会话里正在跑的用户消息一起取消。
    pub fn begin_subagent_continue(
        &self,
        session_id: &str,
    ) -> Option<(CancellationToken, SubagentContinueGuard)> {
        let token = CancellationToken::new();
        {
            let mut map = self
                .subagent_continue
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if map.contains_key(session_id) {
                return None;
            }
            map.insert(session_id.to_string(), token.clone());
        }
        Some((
            token,
            SubagentContinueGuard {
                map: self.subagent_continue.clone(),
                session_id: session_id.to_string(),
            },
        ))
    }

    /// 取消这个会话正在跑的自动续聊。返回「取消到了没有」。
    ///
    /// 用户发了新消息时调用：他已经开口了，后台那一轮不该再替他接着说话。
    pub fn cancel_subagent_continue(&self, session_id: &str) -> bool {
        let token = {
            let map = self
                .subagent_continue
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.get(session_id).cloned()
        };
        match token {
            Some(t) => {
                t.cancel();
                true
            }
            None => false,
        }
    }

    /// 登记一条后台运行。返回运行 id 和守卫；守卫活到任务收尾。
    ///
    /// 在**起任务之前**登记：排队等并发名额的那一段也算「运行中」，用户能在
    /// 界面看见并停掉它。
    pub fn begin_background_run(
        &self,
        parent_session_id: &str,
        definition_id: &str,
        name: &str,
        plan_step_id: Option<&str>,
        cancel: CancellationToken,
    ) -> (String, BackgroundRunGuard) {
        let id = crate::db::new_id();
        let info = BackgroundRunInfo {
            id: id.clone(),
            parent_session_id: parent_session_id.to_string(),
            definition_id: definition_id.to_string(),
            name: name.to_string(),
            plan_step_id: plan_step_id.map(str::to_string),
            started_at: crate::db::now_ms(),
        };
        self.subagent_background
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), BackgroundRun { info, cancel });
        (
            id.clone(),
            BackgroundRunGuard {
                map: self.subagent_background.clone(),
                id,
            },
        )
    }

    /// 所有父会话正在跑的后台子 Agent，按开始时间排。
    ///
    /// 左栏的状态点要知道「这条会话虽然没在生成，但下面还有活」，
    /// 所以不能只按当前会话查。
    pub fn all_background_runs(&self) -> Vec<BackgroundRunInfo> {
        let map = self
            .subagent_background
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<BackgroundRunInfo> = map.values().map(|r| r.info.clone()).collect();
        out.sort_by_key(|r| r.started_at);
        out
    }

    /// 这个父会话正在跑的后台子 Agent，按开始时间排。
    pub fn background_runs(&self, parent_session_id: &str) -> Vec<BackgroundRunInfo> {
        let map = self
            .subagent_background
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<BackgroundRunInfo> = map
            .values()
            .filter(|r| r.info.parent_session_id == parent_session_id)
            .map(|r| r.info.clone())
            .collect();
        out.sort_by_key(|r| r.started_at);
        out
    }

    /// 停掉一条后台运行。返回「找到了没有」——没找到说明它刚好已经跑完。
    pub fn cancel_background_run(&self, id: &str) -> bool {
        let token = self
            .subagent_background
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|r| r.cancel.clone());
        match token {
            Some(t) => {
                t.cancel();
                true
            }
            None => false,
        }
    }

    /// 停掉这个父会话下的全部后台运行，返回停了几条。
    pub fn cancel_background_runs(&self, parent_session_id: &str) -> usize {
        let tokens: Vec<CancellationToken> = self
            .subagent_background
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|r| r.info.parent_session_id == parent_session_id)
            .map(|r| r.cancel.clone())
            .collect();
        for t in &tokens {
            t.cancel();
        }
        tokens.len()
    }

    /// 开一个确认框，返回它的 id 和「等用户点」的那一端。
    ///
    /// 按 id 存进表里：并行的另一轮再开框**不会顶掉**这一个。关框、超时、取消
    /// 都只清自己的 id。
    pub fn open_confirm(&self) -> (String, oneshot::Receiver<Verdict>) {
        let (tx, rx) = oneshot::channel();
        let id = crate::db::new_id();
        if let Ok(mut map) = self.confirm.lock() {
            map.insert(id.clone(), PendingConfirm { tx });
        }
        (id, rx)
    }

    /// 用户点了。id 对得上才认，返回「认了没有」。
    ///
    /// id 对不上是 **no-op**，不 panic、也不落到下一个框上：并行时别的会话可能
    /// 正开着自己的框，认错的话用户在 A 上点的「允许」会兑现 B 的写入。
    /// 兑现过就把它**取走**（`remove`），所以「一次确认只能兑现一次」是结构上
    /// 成立的，不是靠调用方自觉。
    pub fn resolve_confirm(&self, id: &str, verdict: Verdict) -> bool {
        let Ok(mut map) = self.confirm.lock() else {
            return false;
        };
        let Some(p) = map.remove(id) else {
            return false;
        };
        // 接收端可能已经不在了（那一轮被取消、界面被关了）。发不出去就算了：
        // 它本来就已经当成「没等到」处理。
        let _ = p.tx.send(verdict);
        true
    }

    /// 关掉一个确认框（等的人自己收工时用）。只清自己的 id。
    pub fn close_confirm(&self, id: &str) {
        if let Ok(mut map) = self.confirm.lock() {
            map.remove(id);
        }
    }

    /// 这条会话这一轮的「本轮全部允许」旗标。`FrontendConfirmer` 持有同一个 Arc，
    /// 所以收命令能改到正在跑的那一轮。
    pub fn auto_approve_flag(&self, session_id: &str) -> Arc<AtomicBool> {
        let mut map = self
            .auto_approve
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(session_id.to_string())
                .or_insert_with(|| Arc::new(AtomicBool::new(false))),
        )
    }

    /// 新的一轮从逐次确认开始。
    pub fn reset_auto_approve(&self, session_id: &str) {
        if let Ok(mut map) = self.auto_approve.lock() {
            map.insert(session_id.to_string(), Arc::new(AtomicBool::new(false)));
        }
    }

    /// 设置某条会话这一轮的「本轮全部允许」。
    pub fn set_auto_approve(&self, session_id: &str, on: bool) {
        self.auto_approve_flag(session_id)
            .store(on, Ordering::SeqCst);
    }

    /// 某条会话这一轮开着没有。生产路径直接读 `auto_approve_flag` 的 Arc。
    #[cfg(test)]
    pub fn auto_approve(&self, session_id: &str) -> bool {
        self.auto_approve
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|f| f.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// 用户按了 Esc / 点了停止：只停这条会话。
    ///
    /// 返回 `false` = 它已经跑完了（界面上按停止时经常撞到这一下，不是错误）。
    pub fn abort_generation(&self, session_id: &str) -> bool {
        match self.turn_cancel(session_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个用完就删的临时库文件。
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            Self(std::env::temp_dir().join(format!(
                "kivai-state-{tag}-{}.db",
                crate::db::new_id()
            )))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn state(tag: &str) -> (TempDb, AppState) {
        let tmp = TempDb::new(tag);
        let s = AppState::new(tmp.0.clone()).expect("建临时 state");
        (tmp, s)
    }

    /// 自动压缩的连续失败计数：逐次累加、成功清零、按会话分开。
    #[test]
    fn compress_failure_streak_counts_up_and_resets() {
        let (_tmp, s) = state("compress-streak");
        assert_eq!(s.compress_failures("a"), 0);
        assert_eq!(s.note_compress_failure("a"), 1);
        assert_eq!(s.note_compress_failure("a"), 2);
        // 另一个会话各算各的：一个坏会话不该让别的会话也跟着停自动压缩。
        assert_eq!(s.compress_failures("b"), 0);
        s.clear_compress_failures("a");
        assert_eq!(s.compress_failures("a"), 0);
        // 清零后重新数，不是接着 2 往上数。
        assert_eq!(s.note_compress_failure("a"), 1);
    }

    /// 用户点了「允许这一次」→ 等的那一边收到的就是它。
    ///
    /// 顺带钉住**一次确认只能兑现一次**：同一个 id 再点一次是 no-op（`false`），
    /// 不会再送一个一次性令牌出去。
    #[tokio::test]
    async fn the_users_choice_gets_back_to_the_waiter() {
        let (_tmp, s) = state("resolve");
        let (id, rx) = s.open_confirm();

        assert!(s.resolve_confirm(&id, Verdict::Allow));
        assert_eq!(rx.await.unwrap(), Verdict::Allow);
        assert!(
            !s.resolve_confirm(&id, Verdict::Allow),
            "同一个 id 不该能兑现两次"
        );
    }

    /// id 对不上就是 **no-op**：不认、不 panic、也**不会落到下一个框上**。
    ///
    /// 这条防的是「上一轮迟到的回应兑现了这一轮的写入」——两个框长得一模一样，
    /// 界面上完全看不出来，唯一能分开它们的就是这个 id。
    #[tokio::test]
    async fn an_id_that_does_not_match_is_ignored() {
        let (_tmp, s) = state("mismatch");
        let (id, rx) = s.open_confirm();

        assert!(!s.resolve_confirm("别的框的 id", Verdict::Allow));
        assert!(
            s.resolve_confirm(&id, Verdict::Deny),
            "对不上那次不该把真的这次吃掉"
        );
        assert_eq!(rx.await.unwrap(), Verdict::Deny);
    }

    /// 并行时两个确认框**同时挂着**，各点各的。
    ///
    /// 以前是单槽位、新的顶掉旧的；并行后两条会话可能同时在等用户，顶掉一个
    /// 就等于替用户点了一次拒绝。
    #[tokio::test]
    async fn confirms_from_two_sessions_coexist() {
        let (_tmp, s) = state("coexist");
        let (first_id, first_rx) = s.open_confirm();
        let (second_id, second_rx) = s.open_confirm();

        assert_ne!(first_id, second_id);
        assert!(s.resolve_confirm(&second_id, Verdict::Allow));
        assert_eq!(second_rx.await.unwrap(), Verdict::Allow);
        assert!(s.resolve_confirm(&first_id, Verdict::Deny));
        assert_eq!(first_rx.await.unwrap(), Verdict::Deny);
    }

    /// 关掉之后 id 失效——而且**不碰**别人的框。
    #[tokio::test]
    async fn closing_invalidates_that_id_only() {
        let (_tmp, s) = state("close");
        let (id, rx) = s.open_confirm();
        s.close_confirm("别的框的 id");
        assert!(
            s.resolve_confirm(&id, Verdict::Allow),
            "关别人的框不该把当前这个关掉"
        );
        assert_eq!(rx.await.unwrap(), Verdict::Allow);

        // 关掉之后再点：认不出来了
        let (id2, rx2) = s.open_confirm();
        s.close_confirm(&id2);
        assert!(!s.resolve_confirm(&id2, Verdict::Allow));
        assert!(rx2.await.is_err());
    }

    /// 另一条会话开新一轮，不能碰这条会话正挂着的确认框。
    #[tokio::test]
    async fn a_new_turn_in_another_session_keeps_the_confirm() {
        let (_tmp, s) = state("generation");
        let (id, rx) = s.open_confirm();
        let _guard = s.begin_generation("session-b", "dir:c:/other").unwrap();

        assert!(s.resolve_confirm(&id, Verdict::Allow));
        assert_eq!(rx.await.unwrap(), Verdict::Allow);
    }

    /// 同一会话不能同时开两轮；不同会话可以。
    #[tokio::test]
    async fn one_turn_per_session_but_different_sessions_run() {
        let (_tmp, s) = state("turns");
        let first = s.begin_generation("session-a", "dir:c:/a").unwrap();
        assert!(
            s.begin_generation("session-a", "dir:c:/a").is_err(),
            "同一会话第二轮必须被拒绝"
        );
        let second = s.begin_generation("session-b", "dir:c:/b").unwrap();

        assert!(s.turn_cancel("session-a").is_some());
        assert!(s.turn_cancel("session-b").is_some());

        drop(first);
        assert!(s.turn_cancel("session-a").is_none());
        assert!(s.turn_cancel("session-b").is_some());
        drop(second);
    }

    /// 停止只停这一条会话。
    #[tokio::test]
    async fn abort_only_cancels_the_given_session() {
        let (_tmp, s) = state("abort");
        let a = s.begin_generation("session-a", "dir:c:/a").unwrap();
        let b = s.begin_generation("session-b", "dir:c:/b").unwrap();

        assert!(s.abort_generation("session-a"));
        assert!(a.cancel.is_cancelled());
        assert!(!b.cancel.is_cancelled());
        assert!(!s.abort_generation("nobody"));
    }

    /// 「本轮全部允许」按会话隔离；新一轮把它清零。
    #[tokio::test]
    async fn auto_approve_is_per_session() {
        let (_tmp, s) = state("auto");
        let _a = s.begin_generation("session-a", "dir:c:/a").unwrap();
        let _b = s.begin_generation("session-b", "dir:c:/b").unwrap();

        s.set_auto_approve("session-a", true);
        assert!(s.auto_approve("session-a"));
        assert!(!s.auto_approve("session-b"));

        drop(_a);
        let _a2 = s.begin_generation("session-a", "dir:c:/a").unwrap();
        assert!(
            !s.auto_approve("session-a"),
            "新一轮必须从逐次确认开始"
        );
    }

    /// 同组串行、不同组并行；全局上限也挡得住。
    #[tokio::test]
    async fn turn_slots_respect_group_and_limit() {
        let (_tmp, s) = state("slots");
        // 默认上限 1（深度AI 关着）。
        let first = s.try_turn_slot("dir:c:/a").expect("第一条该立刻拿到");
        assert!(s.try_turn_slot("dir:c:/b").is_none(), "全局上限 1 挡住别的组");
        drop(first);

        s.turn_limiter.set_limit(3);
        let a1 = s.try_turn_slot("dir:c:/a").expect("上线后 A 组第一条");
        assert!(
            s.try_turn_slot("dir:c:/a").is_none(),
            "同组第二条必须排队"
        );
        let b1 = s.try_turn_slot("dir:c:/b").expect("不同组可以并行");
        drop(a1);
        let a2 = s.try_turn_slot("dir:c:/a").expect("A 组前一条放了就该进");
        drop(a2);
        drop(b1);
    }

    /// 深度AI 和基础联网的「不支持工具调用」名单互不影响。
    ///
    /// 联网是基础功能：深度AI 里一个模型踩到 400，不该让基础联网直接放弃工具循环。
    #[test]
    fn unsupported_models_are_tracked_per_scope() {
        let (_tmp, s) = state("scope");
        s.mark_unsupported(ToolScope::Deep, "ep", "model-a");
        s.mark_unsupported(ToolScope::Web, "ep", "model-b");

        assert!(s.is_unsupported(ToolScope::Deep, "ep", "model-a"));
        assert!(!s.is_unsupported(ToolScope::Web, "ep", "model-a"));
        assert!(s.is_unsupported(ToolScope::Web, "ep", "model-b"));
        assert!(!s.is_unsupported(ToolScope::Deep, "ep", "model-b"));

        // 设置界面只显示深度AI 那一份。
        assert_eq!(s.unsupported_models(), vec!["ep/model-a".to_string()]);
    }

    /// 前端发过来的四个字符串**必须**就是这四个。
    ///
    /// 拼错一个字母的后果不是「报个错」：serde 拒掉整条 `confirm_tool` 命令，前端
    /// 那边看到的是一次失败的调用，而框还挂着——用户点了允许，什么都没发生，
    /// 直到五分钟超时。`types.ts` 里那份联合类型的字面量是从这儿抄的。
    #[test]
    fn the_four_verdicts_match_what_the_frontend_sends() {
        assert_eq!(
            serde_json::from_str::<Verdict>("\"allow\"").unwrap(),
            Verdict::Allow
        );
        assert_eq!(
            serde_json::from_str::<Verdict>("\"allowRound\"").unwrap(),
            Verdict::AllowRound
        );
        assert_eq!(
            serde_json::from_str::<Verdict>("\"allowAlways\"").unwrap(),
            Verdict::AllowAlways
        );
        assert_eq!(
            serde_json::from_str::<Verdict>("\"deny\"").unwrap(),
            Verdict::Deny
        );
        // 大小写、下划线、多的那个 `d`：一个都不许悄悄收下
        for bad in ["\"Allow\"", "\"allow_round\"", "\"allowed\"", "\"yes\""] {
            assert!(
                serde_json::from_str::<Verdict>(bad).is_err(),
                "{bad} 不该被认成一次允许"
            );
        }
    }
}
