//! agent 循环：一次提问可能要经过几轮「模型要调工具 → 执行 → 把结果还给它」。
//!
//! ## 为什么放在 deep 而不是 provider
//!
//! provider 管的是**一次 HTTP 请求**：拼请求体、读流、把碎片拼成完整响应。它不该
//! 知道什么是工具、什么是白名单，更不该去碰数据库。
//!
//! 循环不一样：它要执行工具、过白名单、拼回灌消息、往界面推事件，最后把整个循环的
//! 产出落库。这是业务逻辑。[`crate::turn`] 已经把两头的准备和收尾共用了，中间这一段
//! 就是本模块。
//!
//! ## 循环的形状
//!
//! ```text
//! loop {
//!     provider::chat_stream(tools = 注册表) → text / thinking / stats / tool_calls
//!     tool_calls 为空 → 这就是最终回答，收工
//!                       （**除非它把调用写成了正文** → 记进 [`TextToolCall`]，收工）
//!                       （**或者把结果写成了正文** → 记进 [`FakeToolResult`]，正文留着）
//!     助手这轮消息（含 tool_calls）压进 msgs
//!     对每个 tool_call：查表 → 有没有工作目录 → 关卡（会动东西的工具在这儿等用户点头）
//!                       → 执行 → 结果压回 msgs
//! }
//! ```
//!
//! **循环没有轮数上限**：模型想调多少次工具就调多少次，直到它自己不再调（给出最终
//! 回答），或者用户按 Esc / 点停止，或者 provider 报错。等用户点确认框不算停——
//! 点完接着跑。理由见 `run_inner` 里 `loop` 上面那段注释。
//!
//! ## 三条纪律
//!
//! 1. **DB 锁纪律**：工具执行全程不碰数据库，所以这里根本不收 `AppState`，只收
//!    一个 `&reqwest::Client`。这不只是遵守 `state::AppState::db` 上那条「锁不跨
//!    await」，也让整个循环可以在没有 app 的情况下离线测（见本模块的测试）。
//!    循环要用的东西若是「得先查库才知道的」（备份放哪儿、能启动哪些应用），由调用方
//!    **先查好**再经 [`AgentEnv`] 传进来，别让循环自己去查。
//! 2. **参数解析失败不算整轮失败**（坑 3）：小模型吐出非法 JSON 是常态，那要变成
//!    一条正常的工具结果回灌，让它下一轮自己改。少了这一步，这个功能会变成一个
//!    「偶尔彻底失败」的功能，而失败点完全不可预测。
//! 3. **工具执行前先发事件**（坑 7）：搜索跑十秒钟，这十秒里没有任何 delta。不发的话
//!    界面看起来就是卡死了，而「它正在读哪个文件」本来就是用户最想知道的事。
//!
//! ## 循环里的错误：保住已经跑出来的东西
//!
//! 第三轮请求失败了，前两轮的正文和轨迹是**真实产出**，不该跟着一起扔掉。所以
//! 内部的 `run_inner` 用 `?` 随便冒错，外层的 [`run`] 把它收进 `AgentOutcome::error`
//! 再连同前面的产出一起交出去。界面上表现为「回答是有的，但末尾多一句失败说明」，
//! 而不是「发了条消息，什么都没发生」。

use crate::cache_stats::CacheScan;
#[cfg(test)]
use crate::tools::confirm::AlwaysDeny;
use crate::capture::CapturedImage;
use crate::domain::ToolSource;
use crate::domain::{
    ChatMessage, ContextBreakdown, FinishReason, GenStats, MediaArtifact, MessageSegment,
    StreamEvent, ToolCall, ToolOutcome, ToolSpec, ToolTrace,
};
use crate::error::{FailureKind, Result};
use crate::permission::PermissionMode;
use crate::provider::{self, ChatRequest};
use crate::stream_segments::SegmentStream;
use crate::tool_replay::{ReplayCall, ReplayOverride, ReplayRound};

/// 一轮工具执行后交给调用方落库的原始结果文件（只有被上下文截断的结果需要）。
pub struct RoundFile {
    pub archive_id: String,
    pub body: String,
}

/// 一个已定稿 API 轮要写进 `tool_rounds` 的全部内容。
pub struct RoundPersist {
    pub round: ReplayRound,
    pub dropped: Vec<ReplayCall>,
    pub overrides: Vec<ReplayOverride>,
    pub files: Vec<RoundFile>,
}

/// 循环和持久化之间的窄接口：循环只把定稿轮次交出去，不碰数据库/数据目录。
///
/// 实现放在命令层：补表头、先把原始结果文件写盘、再追加轮次，都在那边完成，
/// 所以模型下一次请求发出之前，这一轮已经完整落库。
pub trait TurnSink: Send + Sync {
    /// 确保这一轮的工具链表头存在。会话或锚点消息已经不在时返回 `false`。
    fn open_turn(&self, row_id: &str) -> bool;
    /// 落一个定稿轮。返回 `false` 表示表头已经不在了。
    fn save_round(&self, row_id: &str, round: RoundPersist) -> bool;
}

/// 轮内压缩成功、且水位线已经覆盖到真实事件时交给命令层落库的摘要。
pub struct SummaryPersist {
    pub summary: String,
    pub upto_message_id: String,
    /// `None` = 水位线消息及它名下的全部工具轮次都在摘要里；`Some(k)` =
    /// 这条消息名下 `seq >= k` 的工具轮次仍要回放。
    pub upto_tool_round_seq: Option<i64>,
    /// 压缩触发来源：`auto` / `overflow`；只随边界记进库里供界面提示。
    pub source: &'static str,
}

/// 轮内摘要的落库口。实现放在命令层：校验水位线/游标通过后立刻 upsert
/// `session_summaries`，失败时返回 `false`，循环据此不应用这份摘要。
///
/// 连续失败熔断也走这里：状态住在 `AppState`，主对话和基础路径共用同一个计数；
/// 没有落库口的子 Agent 用默认值（不计数），由循环自己的本地闸门兜底。
pub trait SummarySink: Send + Sync {
    /// 校验并落库摘要；成功时返回刚写入的压缩边界（界面立刻据此画分隔线），
    /// 失败返回 `None`（调用方不应用这份摘要）。
    fn save_summary(
        &self,
        summary: SummaryPersist,
    ) -> Option<crate::domain::CompactionBoundary>;
    fn compress_failures(&self) -> usize {
        0
    }
    fn note_compress_failure(&self) -> usize {
        0
    }
}
use crate::tools::confirm::{self, Confirmer};
use crate::tools::result::{tool_denied, tool_error, tool_result};
use crate::tools::{App, ImageSink, MediaSink, ToolBox, ToolCtx, ToolFailure};
use crate::turn::TurnContext;
use crate::workspace::Workspace;
use futures_util::future::join_all;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use tauri::ipc::Channel;
use tokio_util::sync::CancellationToken;

/// 整个循环跑完之后的产出。**成功和失败共用这一个形状**——失败时前面的产出照样在。
pub struct AgentOutcome {
    /// 各轮正文拼起来的最终回答（中间轮次那句「我先看一下目录」也要留着，
    /// 那是模型对自己行为的交代，丢掉的话回答会显得没头没尾）。
    pub text: String,
    /// 各轮推理过程拼起来，只给人看。
    pub thinking: String,
    /// 按模型实际输出顺序排好的内容块（思考 / 正文 / 工具交错的真实次序）。
    ///
    /// `text`/`thinking` 仍然保留：它们是一整轮的可复制文本、也是进下一轮历史的
    /// 那份正文。但界面**按这个字段渲染**——几轮「说一句 → 调工具 → 接着说」
    /// 的节奏只有在这里才留得住；旧消息没有它时退回「思考 → 工具 → 正文」。
    pub segments: Vec<MessageSegment>,
    /// 各轮统计相加。一次都没成功时是 `None`。
    pub stats: Option<GenStats>,
    /// 最后一次请求的停止原因。只用于界面说明和命令层判断（例如长度截断）。
    pub finish: FinishReason,
    /// 这一轮里所有的工具调用轨迹，落进 `messages.tools_json`。
    pub traces: Vec<ToolTrace>,
    /// 这一轮工具产出 / 取回的图片。
    ///
    /// 两种都在这里：模型看过的（截图、读文件，已经随请求发回去了）和
    /// **只给用户看的生成图**（没有进 requests——纯文本对话模型收到图片会 400）。
    /// 这一份是给调用方**落库和界面回看**用的：工具执行时助手消息 id 还没生成，
    /// 所以只能先攒在整轮的结果里（见 `turn::save_assistant`）。
    pub images: Vec<CapturedImage>,
    /// 模型把工具调用**当正文写了出来**（见 `provider::text_shaped_tool_call`）。
    ///
    /// 这**不是**「模型答得不好」，而是「这个模型没有可用的 function calling」——
    /// 所以那一轮正文已经被从 `text` 里摘掉了（一串模板不是回答），改由调用方
    /// 决定怎么跟用户说（`deep::commands` 会把它记进「用不上工具调用」名单）。
    pub text_tool_call: Option<TextToolCall>,
    /// 模型把**工具结果**当正文写了出来——它这一轮没调工具，却交了一份「结果」。
    ///
    /// 和上面那个正好是一对：那是「想调但调不出来」，这是「没调却说调了」。
    /// 这一轮的正文**照原样留着**（不像模板调用那样被摘掉：那串假结果后面常常还跟着
    /// 一段真回答，摘了就是删用户的内容），由调用方决定怎么跟用户说。
    pub text_tool_result: Option<FakeToolResult>,
    /// 中途出错时的说明。有值时 `text` 里仍然是前面几轮的真实产出。
    pub error: Option<String>,
    /// 出错时服务商给的结构化分类（见 [`crate::error::FailureKind`]）。
    ///
    /// 命令层靠它决定「能不能记进能力缓存」「要不要当真做溢出恢复」——这些判断
    /// 都不该再从 `error` 的人话里反解。没有错误时是 `Other`，别读。
    pub error_kind: FailureKind,
    /// 本轮提前生成的 `tool_turns` 行 id。实时工具结果的取回句柄和 wire 调用 id
    /// 都用它拼出最终形状，落库时原样沿用，下一轮回放才能逐字对上。
    /// 没有归档能力（子 Agent）时为空。
    pub tool_turn_row_id: String,
    /// 这一轮实际发起的模型请求数（含首轮和后续工具轮、收尾核对/自动验证；
    /// 上下文溢出的同轮重发不另算一轮）。
    pub rounds: usize,
}

impl AgentOutcome {
    /// 一次**没有发请求**的失败：上一次真实请求已经证明这个模型不能聊天。
    ///
    /// 只有命令层会用它——缓存和「这个模型是谁」都住在那边，循环本身不该认识
    /// 数据库。正文、轨迹、图片全空；错误 = 服务商原话。
    pub fn cached_failure(message: String) -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            segments: Vec::new(),
            stats: None,
            finish: FinishReason::Unknown,
            traces: Vec::new(),
            images: Vec::new(),
            text_tool_call: None,
            text_tool_result: None,
            error: Some(message),
            // 命中缓存本来就是「模型不能聊天」那条结论，记原样传下去，
            // 让命令层下一轮还能接着命中。
            error_kind: FailureKind::ModelUnavailable,
            tool_turn_row_id: String::new(),
            rounds: 0,
        }
    }
}

/// 一次「写在正文里的工具调用」。
#[derive(Debug, Clone, PartialEq)]
pub struct TextToolCall {
    /// 它想调的工具名。**一定在我们注册表里**——认不出来就不算，见那个函数。
    pub tool: String,
    /// 它写出来的原文（压成一行、掐到 [`EXCERPT_CHARS`]），给用户取证用：
    /// 「你说我答得不对，你到底看到了什么」这个问题要有东西可看。
    pub excerpt: String,
}

/// 一次「写在正文里的**假**工具结果」。
///
/// 名字里带 `Fake` 不是夸张：这一轮的 `tool_calls` 是空的，那段结果**没有任何东西
/// 给它背书**（实测原文见 `provider::text_shaped_tool_result`——那份里有个文件名
/// 是它凭记忆写错的）。它冒充的工具名一定在注册表里，不然认不出来就不算。
#[derive(Debug, Clone, PartialEq)]
pub struct FakeToolResult {
    /// 被它冒充的工具名。
    pub tool: String,
    /// 它写出来的原文（压成一行、掐到 [`EXCERPT_CHARS`]）。
    ///
    /// 这一段比 [`TextToolCall::excerpt`] 更该给：模板调用那一段的正文已经被摘掉了，
    /// 用户手上什么都没有；而这一段**会照原样留在对话里**（重开界面也还在），
    /// 用户要判断「它写的和真的差在哪」，就得有一段能和正文对着看的原文。
    pub excerpt: String,
}

/// 会改文件的工具动手之前，先把工作目录记一份。
///
/// 循环只认这一个方法，不知道检查点存在哪儿、怎么存——那套东西是深度AI 的
/// `deep::checkpoints`，实现放在 `deep::commands` 里接过来（见 `agent` 和 `deep`
/// 之间那条单向边界）。基础联网循环和测试给 `None`：那条路上没有本机写工具。
pub trait CheckpointSink: Send + Sync {
    /// `Err` 只用来记一行日志，**不拦这次工具调用**（理由见 `deep::checkpoints`）。
    fn snapshot(
        &self,
        workspace: &Workspace,
        call_id: &str,
        tool: &str,
    ) -> std::result::Result<(), String>;
}

/// 一轮改过文件之后、模型说要收工之前，跑一次**确定性的**验证。
///
/// 循环只认这一个 trait，不知道验证是 `cargo check` 还是 `tsc --noEmit`；实现是
/// `deep::verify`。基础联网循环、子 Agent 和测试给 `None`——那些路要么没有本机
/// 写工具，要么「执行者不该自己给自己出结论」。
///
/// 返回空 = 通过（或者这台电脑上没有可跑的检查）。返回的每一条都是一次**失败**
/// 的检查：它的输出会被原样回灌给模型，让它照着报错接着改。
#[async_trait::async_trait]
pub trait TurnVerifier: Send + Sync {
    /// 用户按了停止就尽快结束（`cancel`）；返回空表示「没有失败要说」，
    /// 调用方自己再查一次取消状态。
    async fn verify(
        &self,
        workspace: &Workspace,
        cancel: &CancellationToken,
    ) -> Vec<VerifyFailure>;
}

/// 一次没通过的自动验证。
#[derive(Clone, Debug)]
pub struct VerifyFailure {
    /// 给人看的检查名（例如 `cargo check（src-tauri）`）。
    pub label: String,
    /// 检查的输出（已经截断过；末尾是最关键的报错）。
    pub output: String,
}

/// 循环要用、但**不属于这一轮对话**的那些东西。
///
/// 为什么不是一个 `AppState`：见模块文档第 1 条。这里只放两样东西——「已经读好的
/// 一份数据」和「一个能问用户的 trait 对象」，循环拿到它们之后一个锁都不用加。
///
/// 结构体而不是参数列表：以后还会往里加（B2 的备份目录、启动应用的名单），
/// 加的时候只动调用方那两处，不用再给 `run` 多挂一个参数、把每个测试也改一遍。
pub struct AgentEnv<'a> {
    /// 谁来问用户「这一步你允许吗」。
    ///
    /// 生产路径上是 `deep::commands::FrontendConfirmer`（弹框、等那一下）。
    /// 离线测试里是 [`AlwaysAllow`](super::confirm::AlwaysAllow) 或
    /// [`AgentEnv::deny_all`]——**没有用户的环境必须显式说自己没有用户**，
    /// 不能因为「忘了传」而变成「谁问都允」。
    pub confirmer: &'a dyn Confirmer,
    /// 覆盖已有文件之前，旧内容备份到哪儿。
    ///
    /// 由调用方**先查好**再传进来（同上面那条纪律：循环不碰库，所以它也不知道
    /// 数据目录在哪）。生产路径上是 `AppState::db_path` 旁边的 `backups\`，
    /// 见 `deep::commands` 里接线那一段。
    pub backup_dir: &'a Path,
    /// 回滚用的检查点（**只有深度AI 主循环给 `Some`**）。
    ///
    /// 和 `backup_dir` 不是一个东西：那个是「这一个文件原来是什么」，这个是
    /// 「工作目录在那一刻整体是什么样」。只有 [`Tool::mutates_files`] 为真的工具
    /// 才会在确认之后、执行之前记一份。
    pub checkpoints: Option<Arc<dyn CheckpointSink>>,
    /// 后台命令的登记处（`kivai_run_command` 的 `background` /
    /// `kivai_command_task` 用）。
    ///
    /// **只有深度AI 的父轮次给 `Some`**：任务要活过一轮对话，所以它住在
    /// `AppState` 上；子 Agent 给 `None`——它起的后台任务不该活到主对话都忘了它，
    /// 也没人能替它停。
    pub background_tasks: Option<&'a dyn crate::tools::background::BackgroundTasks>,
    /// 收工前的自动验证（**只有深度AI 的父轮次给 `Some`**）。
    ///
    /// 它只在这一轮**真的改过文件**、模型也说完了（没有工具调用）之后跑。
    /// 失败会把输出回灌给模型，最多让它修两轮（见 `run_inner` 里的
    /// `VERIFY_MAX_ROUNDS`）。
    pub verify: Option<Arc<dyn TurnVerifier>>,
    /// 能启动的应用名单（`kivai_launch_app` 用）。
    ///
    /// 同样由调用方**先扫好**再传进来：扫开始菜单要读环境变量和目录，而且这一趟
    /// 里面「哪一个是能启动的」必须是一次算好的结果——工具在执行的时候现场再扫一遍的话，
    /// 弹框里显示的那个程序和真正启动的那个就成了两次独立的计算（见 `ToolCtx::apps`）。
    pub apps: &'a [App],
    /// 这一轮模型能看到的**全部**工具。
    ///
    /// 收在这里而不是在执行时临时拼：声明（发给模型的 schema）、查表（执行时按名字
    /// 找工具）、以及提示词里「你手里有什么」必须说的是同一份清单。分开算的话，
    /// 会有「声明里有、执行时找不到」这种只在真机上才看得见的错。
    ///
    /// 这是一个**中立**的 trait 对象：基础那条路的联网循环放 [`ToolList`]
    /// （两个联网工具），深度循环放 `deep::registry::ToolSet`（本地 + 联网 +
    /// 自定义 + MCP）。循环本身不关心它们是谁。
    ///
    /// [`ToolList`]: crate::tools::ToolList
    pub tools: &'a dyn ToolBox,
    /// 模型编了一个查不到的工具名时，那条轨迹记成哪一层。
    ///
    /// 深度循环是 [`ToolSource::Deep`]（它毕竟是在深度循环里发起的）；基础联网
    /// 循环是 [`ToolSource::Web`]。这个值只影响落库和封存，不影响执行。
    pub default_source: ToolSource,
    /// 模型登记产出的落点（`kivai_output` 用）。基础那条路没有这个工具，给 `None`。
    ///
    /// 和 `backup_dir` 同一条纪律：调用方先造好，循环只负责转交。**不是数据库
    /// 句柄**——工具只往缓冲里投草稿，落库在 `deep::commands` 里本轮结束时做。
    pub outputs: Option<&'a dyn crate::tools::OutputSink>,
    /// 这次对话的执行计划（`kivai_plan` 用，也负责每轮尾部注入）。
    ///
    /// **只有深度AI 的父轮次**才给 `Some`。子 Agent、基础联网循环、做梦/压缩
    /// 这类内部调用一律 `None`：执行一步的人不该改计划，内部任务也没有计划。
    pub plan: Option<&'a dyn crate::plan::PlanAccess>,
    /// 外部任务中转（`kivai_relay_*` 用）。
    ///
    /// 和 `plan` 同一档：只有深度AI 的父轮次给 `Some`。子 Agent、基础联网、
    /// 做梦/压缩都没有它——派活是主对话的决定。
    pub relay: Option<&'a dyn crate::relay::RelayAccess>,
    /// 用户浏览器当前页面的只读来源（`kivai_read_page` 用）。
    ///
    /// **只有深度AI 的用户轮次、且这一轮用户明确提到浏览器/网页时才给 `Some`。**
    /// 基础联网循环、测试、以及任何内部/后台调用一律 `None`——「模型不主动看」
    /// 是结构上成立的，不靠提示词自觉。判据在 `deep::tools::page::user_asked`。
    pub page: Option<&'a dyn crate::tools::PageSource>,
    /// 完全权限下模型驱动浏览器工具的通道（`kivai_browser` 用）。
    ///
    /// **只有生效档是 [`PermissionMode::Full`] 时调用方才会给 `Some`。** 基础联网
    /// 循环、测试以及任何内部/后台调用一律 `None`——浏览器动作是给用户当面看着的
    /// 那一轮用的，不是给做梦/压缩这类后台任务用的。
    pub browser: Option<&'a dyn crate::tools::BrowserControl>,
    /// 这一轮生效的权限档（仅可查看 / 默认权限 / 完全权限）。
    ///
    /// 由调用方在轮次开始时从 `meta` 表读一次、整轮不变——循环自己不碰库。
    /// `ToolSet` 已经按它过滤过声明，这里再核一次是**同一条判据的第二道执行点**：
    /// 声明可能来自缓存、工具也可能是运行时才挂上来的，真正调用的那一刻必须再问
    /// 一遍「当前这档准不准用这个工具」。准不准只有一个判据：
    /// [`Tool::required_mode`](crate::tools::Tool::required_mode)。
    ///
    /// 基础联网循环（只有两个联网工具）和测试一律 [`PermissionMode::Default`]。
    pub mode: PermissionMode,
    /// 逐轮落库的窄接口。**只有主对话轮次给 `Some`**：子 Agent 和后台续聊
    /// 不登记工具链，给 `None`；测试不给也能跑。
    pub turn_sink: Option<&'a dyn TurnSink>,
    /// 轮内摘要的落库口。主对话和后台续聊给 `Some`；子 Agent/测试给 `None`
    /// （只在这次运行的内存里压缩，不写 `session_summaries`）。
    pub summary_sink: Option<&'a dyn SummarySink>,
    /// 这个会话读过哪些文件（[`crate::tools::read_state::ReadState`]）。
    ///
    /// 给 `kivai_read_file` 做重复读取去重，也是压缩后重新摆文件内容的来源。
    /// 主对话按会话给；子 Agent 每次运行各拿一份新的（它和父会话不共享上下文）；
    /// 基础对话这条路没有文件工具，给 `None`。
    pub read_state: Option<&'a crate::tools::read_state::ReadState>,
    /// 这个会话里用户附过的文本（`kivai_read_file` 的 `attachment` 参数用）。
    ///
    /// **只有深度AI 的主对话轮次给 `Some`**。基础对话没有文件工具；子 Agent 不该
    /// 看见父会话的附件；做梦/压缩等内部调用也没有。
    pub attachments: Option<&'a dyn crate::tools::AttachmentSource>,
    /// 本地文字识别引擎（`kivai_ocr_image` 和 `kivai_read_file` 读扫描版 PDF 用）。
    ///
    /// 主对话在开轮时从 [`crate::ocr::active_service`] 取一次；没有可用的识别
    /// 提供方时给 `None`，工具会明确告诉模型去「模型 → 文字识别模型」里配置。基础
    /// 联网循环没有本机文件工具，给 `None`。
    ///
    /// 这里放的是**已经解析好**的引擎把手：插件发现要扫目录、查授权，和 `apps`
    /// 同一条纪律——调用方先查好，循环和执行工具的那一步不碰库。
    pub ocr: Option<Arc<dyn crate::document::PageOcr>>,
    /// 语音转写后端（`kivai_transcribe_audio` 用）。
    ///
    /// 主对话开轮时从 [`crate::voice::active_service`] 取一次；没有可用的语音
    /// 提供方时给 `None`，工具会明确告诉模型去「模型 → 语音识别模型」里配置。
    /// 基础联网循环没有文件工具，给 `None`。
    pub audio_asr: Option<Arc<dyn crate::voice::file_transcribe::AudioFileTranscriber>>,
}

#[cfg(test)]
impl AgentEnv<'static> {
    /// 「谁问都拒」——**测试**里那个「没有用户」的环境。
    ///
    /// 名字取得这么直白是为了在测试里一眼看出来：**这条测试里没有任何一步会被允许**，
    /// 所以它断言的一定是「拒绝路径」。（要测「允许了会怎样」得显式塞
    /// [`AlwaysAllow`](super::confirm::AlwaysAllow)，那也是个只给测试用的类型。）
    ///
    /// 生产路径上没有它的位置：那边一律是 `commands::FrontendConfirmer`（真的去问）。
    /// `cfg(test)` 就是这句话的执行方式——真代码里想拿它顶一下，编译不过。
    ///
    /// `backup_dir` 给的是**空路径**，和 [`ToolCtx::reading`] 同一个理由：这条路上
    /// 一次写入都不会被允许，所以它永远走不到备份那一步；真要走到，复制一定失败、
    /// 那次写被拒——fail-closed，而不是往某个相对路径里丢文件。
    ///
    /// `apps` 同理给空切片：这份环境里一个程序都启动不了。要用真名单的测试得自己
    /// 拼一个 `AgentEnv`（就像它们拼 `AlwaysAllow` 那样）。
    pub fn deny_all() -> Self {
        static ALWAYS_DENY: AlwaysDeny = AlwaysDeny;
        Self {
            confirmer: &ALWAYS_DENY,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            // 本地工具，和「没有 MCP」那条路一致。这一份环境里模型能看到的就是它们，
            // 于是这些测试断言的仍然是「本地工具被允许/被拒」那条路径。
            tools: local_tools(),
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            // 测试环境按默认权限算：`deny_all` 断言的本来就是「确认那一步拒绝」。
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            // 测试里不记读取状态：每次读都拿全文。
            read_state: None,
            attachments: None,
            // 测试环境没有识别引擎：`kivai_ocr_image` 会走「没有提供方」那条错路。
            ocr: None,
            audio_asr: None,
        }
    }
}

/// 测试专用：把深度AI 注册表那张静态表包成 [`ToolBox`]。
///
/// 中立层的测试只借它来跑「本地工具那条路」；生产代码不会用到——基础联网循环
/// 用的是 [`crate::tools::ToolList`]。
#[cfg(test)]
struct LocalTools(&'static [&'static dyn crate::tools::Tool]);

#[cfg(test)]
fn local_tools() -> &'static LocalTools {
    static T: std::sync::OnceLock<LocalTools> = std::sync::OnceLock::new();
    T.get_or_init(|| LocalTools(crate::deep::registry::all()))
}

#[cfg(test)]
impl ToolBox for LocalTools {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn specs(&self) -> Vec<ToolSpec> {
        self.0.iter().map(|t| t.spec()).collect()
    }

    fn find(&self, name: &str) -> Option<&dyn crate::tools::Tool> {
        self.0.iter().copied().find(|t| t.name() == name)
    }

    fn names(&self) -> Vec<String> {
        self.0.iter().map(|t| t.name().to_string()).collect()
    }
}

/// 同一时刻上下文里最多带多少张工具图片（滑动窗口，不是整轮总数）。
///
/// 一张 1568px 的 PNG 常见 1～3 MB，base64 再涨三分之一；12 张已经接近很多
/// 云端接口的请求体上限。超过窗口时**不拒收新图**：新图照收，更早的工具图从
/// 上下文里换成文字占位（见 [`age_tool_images`]），模型可以接着截图迭代。
const MAX_IMAGES_PER_TURN: usize = 12;

/// 图片原始字节上限（编码后、base64 之前）：上下文里的工具图窗口和一轮生成的图
/// 共用这个数。
const MAX_IMAGE_BYTES_PER_TURN: usize = 24 * 1024 * 1024;

/// 一整轮最多生成多少张图。生成图只落库/显示、不进上下文，没有旧图占位可说，
/// 超了直接拒。
const MAX_GENERATED_IMAGES_PER_TURN: usize = 12;

/// `push_tool_images` 拼出的那条 user 消息固定以这句开头；[`age_tool_images`]
/// 靠它认出「这是工具取回的图」，不碰用户自己附的图。
const TOOL_IMAGE_PREFIX: &str = "（这是工具";

/// 跑一轮完整的对话循环。
///
/// 参数里没有 `AppState` 是**故意的**，理由见模块文档第 1 条。
///
/// `workspace` 只回答一件事：**这一轮能不能用「本机工具」**（`Tool::is_local`）。
/// 它和 `env.tools` 里有没有本地工具是两个问题——深度那条路由 `Access` 决定放不放
/// 本地工具，基础联网那条路根本没有本地工具、恒为 `None`。
///
/// 提示词**不在这里拼**：深度AI 的提示词归 `deep::prompt`，基础联网循环的提示词
/// 归 `memory`。循环只负责「模型要调工具 → 执行 → 回灌」，不知道自己在服务哪一层。
#[allow(clippy::too_many_arguments)]

/// `ToolCtx::images` 的生产实现：把这一轮接受的图片攒起来。
///
/// `drain` 只是把「这一次调用新加的那几张」取走，交给循环拼成一条 user 消息。
/// 工具取回的图不在这里限总量：上下文里的滑动窗口由 [`age_tool_images`] 在每轮
/// 追加之后统一裁剪；这里只管两张会撑爆内存/请求体的情况——单张过大，以及
/// 生成图（不进上下文、没有占位一说）的整轮硬上限。
#[derive(Default)]
struct ImageBuffer {
    /// 模型下一轮要看的图（截图 / 读文件）。会被拼成一条带图的 user 消息。
    pending: Mutex<Vec<CapturedImage>>,
    /// 只给用户看的生成图。**不进请求体**。
    generated: Mutex<Vec<CapturedImage>>,
    /// 这一轮已生成的图：(张数, 原始字节数)。
    generated_used: Mutex<(usize, usize)>,
}

impl ImageBuffer {
    fn take(&self) -> Vec<CapturedImage> {
        self.pending
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default()
    }

    fn take_generated(&self) -> Vec<CapturedImage> {
        self.generated
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default()
    }

    fn accept(
        &self,
        image: CapturedImage,
        generated: bool,
    ) -> std::result::Result<(), ToolFailure> {
        if image.bytes.len() > MAX_IMAGE_BYTES_PER_TURN {
            return Err(ToolFailure::failed(
                "这一张图的原始大小就超过了图片总量上限，收不下。",
            ));
        }
        if generated {
            let mut used = self
                .generated_used
                .lock()
                .map_err(|_| ToolFailure::failed("图片缓冲已经坏了，这次没有交回图片。"))?;
            if used.0 + 1 > MAX_GENERATED_IMAGES_PER_TURN {
                return Err(ToolFailure::failed(format!(
                    "这一轮已经生成了 {MAX_GENERATED_IMAGES_PER_TURN} 张图片，不再收了。"
                )));
            }
            if used.1 + image.bytes.len() > MAX_IMAGE_BYTES_PER_TURN {
                return Err(ToolFailure::failed(
                    "这一轮生成图片的总量已经到上限，再收会超出限制。",
                ));
            }
            used.0 += 1;
            used.1 += image.bytes.len();
            drop(used);
        }
        let list = if generated {
            &self.generated
        } else {
            &self.pending
        };
        list.lock()
            .map_err(|_| ToolFailure::failed("图片缓冲已经坏了，这次没有交回图片。"))?
            .push(image);
        Ok(())
    }
}

impl ImageSink for ImageBuffer {
    fn offer(&self, image: CapturedImage) -> std::result::Result<(), ToolFailure> {
        self.accept(image, false)
    }

    fn offer_generated(&self, image: CapturedImage) -> std::result::Result<(), ToolFailure> {
        self.accept(image, true)
    }
}

/// 一次调用交回的两类图。`visible` 会进请求，`generated` 只落库/显示。
#[derive(Debug, Default)]
struct ShotImages {
    visible: Vec<CapturedImage>,
    generated: Vec<CapturedImage>,
}

/// 一次工具调用的媒体通道。
///
/// 进度事件**当场带上这次调用的 id**；产物先攒在这里，调用结束由
/// `execute_one` 收进轨迹。不做「按工具名/顺序事后贴」：那样同名调用交错或
/// 将来并行时会把进度/产物贴到错误的行上。
struct MediaCallSink<'a> {
    id: &'a str,
    tx: &'a Channel<StreamEvent>,
    artifact: Mutex<Option<MediaArtifact>>,
}

impl MediaSink for MediaCallSink<'_> {
    fn progress(&self, progress: Option<u32>, note: &str) {
        // 通道关了（界面切走/这一轮被杀）就丢掉：进度是展示信息，不该影响生成。
        let _ = self.tx.send(StreamEvent::ToolProgress {
            id: self.id.to_string(),
            progress,
            note: note.to_string(),
        });
    }

    fn artifact(&self, artifact: MediaArtifact) {
        if let Ok(mut slot) = self.artifact.lock() {
            *slot = Some(artifact);
        }
    }
}

/// 一次工具调用的产出登记通道。
///
/// 照常把草稿转发给 `env.outputs`（登记落点不变），只是顺手记下**这次调用**登记的
/// 路径，调用结束后挂进轨迹的 `output_path`——界面拿它在工具行放定位图标，和媒体
/// 工具的 `artifact` 同一个用途。每次调用新建，并行调用之间不会串。
struct OutputCallSink<'a> {
    inner: &'a dyn crate::tools::OutputSink,
    path: Mutex<Option<String>>,
}

impl crate::tools::OutputSink for OutputCallSink<'_> {
    fn offer(
        &self,
        draft: crate::tools::OutputDraft,
    ) -> std::result::Result<(), crate::tools::ToolFailure> {
        let path = draft.path.clone();
        self.inner.offer(draft)?;
        if let Ok(mut slot) = self.path.lock() {
            *slot = Some(path);
        }
        Ok(())
    }
}

impl OutputCallSink<'_> {
    fn take(&self) -> Option<String> {
        self.path.lock().ok().and_then(|mut slot| slot.take())
    }
}

pub async fn run(
    client: &reqwest::Client,
    ctx: TurnContext,
    model: &str,
    workspace: Option<&Workspace>,
    env: &AgentEnv<'_>,
    tx: &Channel<StreamEvent>,
    cancel: CancellationToken,
) -> AgentOutcome {
    let mut acc = Acc {
        cache: CacheScan::new(ctx.prev_request),
        // 有落库口才提前生成行 id：实时句柄从第一发起就是最终 `ar_…`，
        // 下一轮回放才能逐字对上；子 Agent/后台续聊不落库，保持空串。
        tool_turn_row_id: if env.turn_sink.is_some() {
            crate::db::new_id()
        } else {
            String::new()
        },
        ..Acc::default()
    };
    if let Some(sink) = env.turn_sink {
        acc.store_enabled = sink.open_turn(&acc.tool_turn_row_id);
    }
    if let Err(e) = run_inner(client, ctx, model, workspace, env, tx, cancel, &mut acc).await {
        // 流在吐到一半时断了：provider 把已经出现的正文挂在错误上（见
        // `KivaiError::Stream`），这里必须收进 `acc`。丢了它，界面上已经流出来的
        // 半截回答会在收尾重读时凭空消失。
        acc.push_partial(&crate::turn::partial_of(&e));
        acc.error_kind = e.failure_kind();
        acc.error = Some(e.to_string());
    }
    acc.finish()
}

// ── 一轮里的工具上下文：全量留在请求里，溢出了才压 ──────────────────
//
// 工具的**采集上限不动**（读文件 256KB、命令每条流 64KB……），但回灌给模型的
// 文本在生成层再限一次：单条结果最多约 8k token，Read 2,000 行、命令 30k 字符
// （`tool_replay::cap_for_context`，本轮执行和历史回放共用）。
//
// 请求里不再按轮次丢原文：前缀只追加、不重排，缓存命中率靠这一点。水位线之前
// 的旧调用由会话摘要统一压缩；水位线之后的所有工具链都成对回放。
//
// 原文在工具结果文件里：每轮执行完就落库，句柄统一是 `ar_…`。
// 需要细节时用 `kivai_tool_result` 取回，或者重新调用工具。
//
// 只有服务商已经报「上下文超窗」时，`shrink_tool_context` 才把所有工具结果
// 压到头尾重发一次——那是最后一手，不是日常策略。
//
// 整对保留同样满足两家协议的配对要求：assistant(tool_calls) 后面永远跟着
// 自己的全部 tool 结果。
/// 溢出重试时，单条工具结果压到约多少 token。
const OVERFLOW_RESULT_TOKENS: usize = 4_000;

/// 每一轮工具调用的消息区间：从带 `tool_calls` 的 assistant 开始，
/// 到下一条这样的 assistant（或结尾）为止。历史回放里的 assistant 没有
/// `tool_calls`（见 `turn::history_for_model`），所以这里只会命中本轮循环新增的。
fn tool_rounds(messages: &[ChatMessage]) -> Vec<(usize, usize)> {
    let starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
        })
        .map(|(i, _)| i)
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(k, &start)| (start, starts.get(k + 1).copied().unwrap_or(messages.len())))
        .collect()
}

fn drop_round_images(messages: &mut [ChatMessage], start: usize, end: usize) {
    for m in &mut messages[start..end] {
        if m.role == "user" && !m.images.is_empty() {
            // 区间内带图的 user 消息只可能来自工具（见 `run_inner` 里
            // `user_with_images` 那段）；真正的用户附件在第一条工具消息之前，
            // 不在任何 round 区间里，不会被动到。
            m.images.clear();
            if !m.content.contains("图片已省略") {
                m.content.push_str("（图片已省略；需要时重新调用工具取。）");
            }
        }
    }
}

/// 把上下文里较早的工具图片换成文字占位，只留最近的窗口。
///
/// 按 [`MAX_IMAGES_PER_TURN`] 张和 [`MAX_IMAGE_BYTES_PER_TURN`] 字节从最新往回数；
/// 超出窗口的旧图清空 `images` 并在那条消息正文末尾补一句说明。**不拒收新图**：
/// 模型可以连续截图 / 读图，上下文里始终只留最近一批（2026-12-26 定，替代原来
/// 「攒满 6 张就报错」的硬上限）。
///
/// 只认 [`push_tool_images`] 拼出的那条 user 消息（固定前缀 [`TOOL_IMAGE_PREFIX`]），
/// 用户自己附的图不动。返回清掉的张数。
fn age_tool_images(slice: &mut [ChatMessage]) -> usize {
    age_tool_images_with(slice, MAX_IMAGES_PER_TURN, MAX_IMAGE_BYTES_PER_TURN)
}

fn age_tool_images_with(slice: &mut [ChatMessage], max_images: usize, max_bytes: usize) -> usize {
    let mut images_left = max_images;
    let mut bytes_left = max_bytes;
    let mut evicted = 0usize;
    // 从最新的一条消息往回走；同一条消息里越靠后的图越新。
    for m in slice.iter_mut().rev() {
        if m.role != "user" || m.images.is_empty() || !m.content.starts_with(TOOL_IMAGE_PREFIX) {
            continue;
        }
        let total = m.images.len();
        let mut keep = 0usize;
        for img in m.images.iter().rev() {
            // ImagePart 里是 base64，按 3/4 换回原始字节。
            let bytes = img.data.len() / 4 * 3;
            if images_left == 0 || bytes > bytes_left {
                break;
            }
            images_left -= 1;
            bytes_left -= bytes;
            keep += 1;
        }
        if keep < total {
            let omitted = total - keep;
            m.images.drain(..omitted);
            m.content.push_str(&format!(
                "（较早的 {omitted} 张图片已省略：上下文只留最近的一批，需要时重新调用工具取。）"
            ));
            evicted += omitted;
        }
    }
    evicted
}

/// 压一轮的工具结果。只用于上下文溢出重试——那是模型已经连请求都发不出去的
/// 最后一手，所以连失败/拒绝的错误正文也一起压，并且给每条补上 live 句柄。
fn clip_round_results(
    messages: &mut [ChatMessage],
    start: usize,
    end: usize,
    max_tokens: usize,
    marker: fn(usize) -> String,
) {
    for m in &mut messages[start..end] {
        if m.role != "tool" {
            continue;
        }
        m.content = crate::tokens::clip_tokens_head_tail(&m.content, max_tokens, marker);
    }
}

/// 服务商已经用「上下文超出窗口」拒绝过之后的最后一手：**所有**轮次的工具结果
/// 都压到头尾。只碰工具结果和工具取回的图，不删消息、不拆调用配对。
fn shrink_tool_context(messages: &mut [ChatMessage]) {
    for (start, end) in tool_rounds(messages) {
        clip_round_results(
            messages,
            start,
            end,
            OVERFLOW_RESULT_TOKENS,
            crate::tool_replay::live_omitted_marker,
        );
        drop_round_images(messages, start, end);
    }
}

/// 聚合预算里被换下来的结果保留多少字的开头预览。
///
/// 目的是够看清「这是什么结果、大概长什么样」，真要细节就按句柄取回。
/// 和单回合历史裁剪共用同一个常量，两层预览不会越长越不一致。
const AGGREGATE_PREVIEW_CHARS: usize = crate::tool_replay::ROUND_PREVIEW_CHARS;

/// 一条助手消息派出的这批工具结果，合计最多占全局预算的三分之一。
///
/// 单条结果由 L1 限长，这里管的是**一批**：一次并行读 20 个文件、每个几千 token，
/// 单条都没超，合起来能把这一轮直接顶出窗口。三分之一是经验值：剩下三分之二
/// 留给历史、回放和工具说明。窗口太小时给下限，免得每次都被误伤。
fn round_tool_results_budget(window: usize, max_tokens: Option<u32>) -> usize {
    (crate::context_budget::global_context_budget_tokens(window, max_tokens) / 3)
        .clamp(1_500, 20_000)
}

/// 把一批工具结果压进合计预算：从**最旧**的开始换成「开头预览 + 取回句柄」，
/// 最新的那条永远保留全文。
///
/// 这不是删除：原文随轮落进工具结果文件，句柄是 `ar_…`，`kivai_tool_result`
/// 随时能取回。没有句柄的结果（子 Agent 没有归档）不动——换了就真取不回来了。
///
/// 返回这次真正换掉的 `(旧句柄, 预览文本)`，由调用方交给归档层冻结。只在
/// 这一轮生效的替换会在下一轮变回全文，前缀缓存和历史一致性都保不住。
fn mask_round_tool_results(
    msgs: &mut [(ChatMessage, String)],
    budget: usize,
) -> Vec<ReplayOverride> {
    if msgs.len() < 2 {
        return Vec::new();
    }
    let total = |msgs: &[(ChatMessage, String)]| {
        msgs.iter()
            .map(|(m, _)| crate::tokens::chat_message_tokens(m))
            .sum::<usize>()
    };
    let mut used = total(msgs);
    let mut masked = Vec::new();
    for i in 0..msgs.len() - 1 {
        if used <= budget {
            break;
        }
        let (message, handle) = &mut msgs[i];
        if handle.is_empty() {
            continue;
        }
        let before = crate::tokens::chat_message_tokens(message);
        let content = std::mem::take(&mut message.content);
        let n = content.chars().count();
        if n <= AGGREGATE_PREVIEW_CHARS {
            message.content = content;
            continue;
        }
        let head: String = content.chars().take(AGGREGATE_PREVIEW_CHARS).collect();
        message.content = format!(
            "{head}\n\n{}{}",
            crate::tool_replay::live_omitted_marker(n - AGGREGATE_PREVIEW_CHARS),
            crate::tool_replay::truncation_footer(Some(handle.as_str()))
        );
        let after = crate::tokens::chat_message_tokens(message);
        used = used.saturating_sub(before).saturating_add(after);
        masked.push(ReplayOverride {
            archive_id: handle.clone(),
            replacement: message.content.clone(),
        });
    }
    masked
}

/// 一次请求的上下文构成（估字数）。
///
/// 只服务「上下文用量」浮窗的分类，不参与任何硬预算。三处归属和用户 2026-11-22
/// 定的一致：
///
/// - **系统提示词**：所有 system 消息，扣掉压缩摘要和子 Agent 名单；
/// - **工具及子Agent**：真正发出去的 tools 数组，加子 Agent 名单那一段 system
///   文字（名单物理上在 system 里，但归属是子 Agent 能力）；
/// - **工具参数**：assistant 的 `tool_calls`（工具名 + 参数 JSON）；
/// - **工具结果**：请求里**所有** `tool` 消息。两项都含历史回放和本轮刚执行的
///   调用。以前只认 `replay_` 前缀，本轮工具结果不进统计，压缩判据因此偏小
///   （2026-12-03 改成全量）；12-14 再把参数和结果拆开：回放成本大头在结果，
///   不拆就看不出裁剪省了什么。
///
/// 回放的正文和历史消息的正文都可能被生成层的限长或上下文溢出兜底整理过；
/// 这里量的是**整理之后**、真正发出去的那一份。
pub(crate) fn context_breakdown(
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    summary_tokens: usize,
    roster_tokens: usize,
) -> ContextBreakdown {
    use crate::tokens::{
        approx_structured_tokens, approx_tokens, chat_message_estimate, chat_message_tokens,
    };

    let mut system: usize = messages
        .iter()
        .filter(|m| m.role == "system")
        .map(|m| approx_tokens(&m.content))
        .sum();
    // 摘要和名单是 system 里的两段，但各有归属；不扣掉就会在两类里各算一遍。
    system = system
        .saturating_sub(summary_tokens)
        .saturating_sub(roster_tokens);

    let tools_tokens = tools
        .map(|specs| {
            // 用真正发出去的那个形状量（`provider::tools_json` 的包装层也算上），
            // 别拿 `ToolSpec` 自己的序列化糊弄——它少了 `type`/`function` 两层。
            // 工具声明是 JSON：按结构化密度（2 字符/token）估，和回放参数同一口径。
            let wire = provider::tools_json(specs);
            approx_structured_tokens(&serde_json::to_string(&wire).unwrap_or_default())
        })
        .unwrap_or(0)
        + roster_tokens;

    let mut replay_tokens = 0;
    let mut replay_args_tokens = 0;
    for m in messages {
        if m.role == "tool" {
            // 归传回来的结果（历史回放和本轮执行都在这里）。
            replay_tokens += chat_message_tokens(m);
        } else if m.role == "assistant"
            && let Some(calls) = &m.tool_calls
        {
            // assistant 的正文/思考可能为空，参数全在 tool_calls 上。按请求里真正
            // 发出的那一份量；参数是 JSON，和上下文估算共用同一条结构化口径。
            // 回放行 v4 会还原当时的助手正文和思考块（制图测试里思考占十几万），
            // 不算进来就会在前端变成一大块「估算误差」。
            let message = chat_message_estimate(m);
            replay_tokens += message.total();
            for call in calls {
                let n = approx_tokens(&call.name) + approx_structured_tokens(&call.arguments);
                replay_args_tokens += n;
            }
            // `chat_message_estimate` 已经包含 tool_calls 的名字+参数，所以上面
            // 只统计 args 份额，不再重复累加。
        }
    }

    ContextBreakdown {
        system_tokens: system as u64,
        tools_tokens: tools_tokens as u64,
        replay_tokens: replay_tokens as u64,
        replay_args_tokens: Some(replay_args_tokens as u64),
        summary_tokens: summary_tokens as u64,
    }
}

// ── 长任务的进度核对 ──────────────────────────────────────────────────
//
// 循环没有轮数上限（用户 2026-10-18 定），所以长任务可能跑到几十轮。跑到后面，
// 模型容易忘记最初的目标、在原地反复试同一个动作。这里按轮数往**这一次请求**里
// 塞一句核对提示，把它拉回「目标 / 进度 / 是否重复」三件事上。
//
// 这不是轮数上限，也不改变任何终止条件：模型仍然只会在「不再调工具 / 用户取消 /
// provider 报错 / 进程退出」时停下来。提醒只是提高它自查的概率，不保证一定纠偏。

// 文案按触发次序分档，周期版三版轮换。同一句话反复念，模型会把它当背景噪音；
// 换一个角度问，才更容易让它真的停下来想一下。
const NUDGE_FIRST: &str = r#"## 进度检查（第一次）

心里核对，不要输出汇报：最初目标是什么？这一步还在为它服务吗？已完成什么、还差什么？最近是不是在重复同一个动作、进展很小？

还在推进就继续；打转就换做法；卡住就把卡点和试过的办法交给用户。这不是收尾信号。"#;

const NUDGE_SECOND: &str = r#"## 进度检查（第二次）

又过 25 轮，只问一件事：实际多了什么？有可验证的结果（新文件、新信息、问题真正解决）就继续；只是多调了几次工具、换了几组参数，状态和 25 轮前一样，就换一种明显不同的做法，或把卡点、试过的办法和你的判断交给用户。不要用「还在做」回答；说不清多了什么，就按卡住处理。"#;

const NUDGE_THIRD: &str = r#"## 进度检查（第三次）

又过 20 轮。仍没有实质进展，就说明再试一次不会有用：同一个动作不要再重复，也不要只换参数继续撞；要么换一种明显不同的做法，要么把卡点、试过的办法和你的判断交给用户。有进展就继续。轮次多不是问题，原地消耗才是。"#;

/// 第 75 轮之后每 20 轮轮换一次。三版都不写轮数，所以换节奏时不用改文案。
const NUDGE_PERIODIC: [&str; 3] = [
    r#"## 进度检查

例行核对：最初目标是什么？这一步还在为它服务吗？做到哪、还差什么？还在推进就继续；一直在重复同一个动作、没有新信息，就换做法或把卡点交给用户。"#,
    r#"## 进度检查

看最近几轮：是不是同一个工具、同一类参数在反复试？每次试完有没有新信息？没有新信息就不是在推进——换做法；换不动就把卡点和试过的办法交给用户。"#,
    r#"## 进度检查

任务已经跑了很久，继续试的收益还有多大？收益很小就把已完成什么、还差什么、卡在哪里交给用户决定；确实还差关键一步就做完。不要无限试错，也不要没做完就说做完了。"#,
];

/// 长任务跑到一定轮数后，往**这一次请求**的末尾塞一条核对提示。
///
/// 只活一次请求：`run_inner` 在发请求前 push、拿到响应后立刻 pop。不 pop 的话，
/// 它会跟着 `messages` 一直留在上下文里，每轮都被重发一遍——最后变成模型眼里一段
/// 摘不掉的旧指令，而用户看不到任何异常。
///
/// 放消息尾部、不并进第一条 system：
/// - 第一条 system 是前缀缓存的开头，每触发一次就改它，后面整段缓存全废；
/// - 尾部的 system 离这次决策最近，模型更容易把它当成「现在的提醒」。
///
/// 轮数按 `run_inner` 里的 `round` 算，它是**已完成的工具轮数**。`round == 30`
/// 表示跑完 30 轮工具、准备第 31 次模型决策；界面上的轮次是 `round + 1`，所以
/// 这里比界面少 1。提醒发生在「第 30 轮工具刚跑完」那一刻，而不是模型看到
/// 「第 30 轮」标签之后。
///
/// 节奏是 30 → 55（+25）→ 75（+20）→ 之后每 20 轮。30 轮先建立核对习惯；
/// 55 轮问「这 25 轮实际多了什么」；75 轮再隔 20 轮，没进展就停止重复、
/// 升级到问用户；再往后用三版短核对轮换，避免模型对同一段话免疫。
fn progress_nudge(round: usize) -> Option<&'static str> {
    match round {
        30 => Some(NUDGE_FIRST),
        55 => Some(NUDGE_SECOND),
        75 => Some(NUDGE_THIRD),
        r if r > 75 && (r - 75) % 20 == 0 => {
            Some(NUDGE_PERIODIC[((r - 75) / 20 - 1) % NUDGE_PERIODIC.len()])
        }
        _ => None,
    }
}

/// 收尾核对最多补几轮。用户 2026-11-18 定的默认值（2 轮）。
const PLAN_CHECK_MAX_ROUNDS: usize = 2;

/// 收工前自动验证失败之后，最多让模型「照着报错再改」几轮。
///
/// 和计划核对一样定在 2：第一轮修，第二轮是最后一次机会（那一轮的提示会要求它
/// 修不好就如实说）。**不能再多**——检查本身要花时间，模型钻牛角尖时会把同一个
/// 报错反复「修」下去，而用户要的是知道哪里没过，不是无限重试。
const VERIFY_MAX_ROUNDS: usize = 2;

/// 计划还有没落定的步骤、模型却已经进入最终回答时，下一轮请求尾部补的话。
///
/// **不主动把步骤标成 done**：这一层只把事实和选择摆出来，状态必须由模型
/// 通过 `kivai_plan` 自己写回。自动替它标完成，等于替它撒谎。
fn plan_check_note(check: &crate::plan::FinishCheck) -> String {
    use crate::plan::StepStatus;

    let mut s = String::new();
    s.push_str("## 收尾核对（计划还没有落定）\n\n");
    s.push_str(&format!(
        "计划目标：{}\n",
        crate::plan::truncate(check.goal.trim(), 160)
    ));
    s.push_str("还没落定的步骤：\n");
    for step in check.unfinished.iter().take(10) {
        let label = match step.status {
            StepStatus::InProgress => "进行中",
            StepStatus::Blocked => "等用户回答",
            StepStatus::Pending => "未开始",
            StepStatus::Done => "已完成",
            StepStatus::Skipped => "已跳过",
        };
        s.push_str(&format!(
            "- {}（{}）：{}\n",
            step.id,
            label,
            crate::plan::truncate(step.title.trim(), 60)
        ));
    }
    if check.unfinished.len() > 10 {
        s.push_str(&format!("- …还有 {} 步\n", check.unfinished.len() - 10));
    }
    if !check.requirements.is_empty() {
        s.push_str("原始需求（最终回答要逐条说清是否满足）：\n");
        for (i, r) in check.requirements.iter().enumerate() {
            s.push_str(&format!(
                "R{}：{}\n",
                i + 1,
                crate::plan::truncate(r.trim(), 80)
            ));
        }
    }
    if !check.uncovered.is_empty() {
        let list = check
            .uncovered
            .iter()
            .map(|i| format!("R{i}"))
            .collect::<Vec<_>>()
            .join("、");
        s.push_str(&format!(
            "还没被任何未跳过步骤覆盖（covers）的需求：{list}。\
             收尾前把对应需求补进步骤的 covers，或说明为什么不做。\n"
        ));
    }
    s.push_str(
        "\n如果这些步骤其实已经做完：先调用 `kivai_plan` 整份写回，把状态改成 done\
         （`done_when` 都达到了才能标 done）；确实不需要做的标成 skipped 并写一句原因。\n\
         如果还没做完：继续做，不要把它说成已完成。如果刚才那段回答把没做完的说成了做完，\
         最终回答里要更正。\n\
         如果现在必须问用户才能继续：把那一步标成 blocked，写清问题、选项和已经查过什么，\
         然后停下来问。\n\
         先把计划状态落定，再给最终回答。",
    );
    s
}

/// 自动验证没过时，下一轮请求尾部补的话。
///
/// 报错原样摆出来，不替模型转述成「编译错误」——真正有用的是那行
/// `error[E0382]: ...  --> src/main.rs:12:5`。只留每个检查的尾巴：
/// 编译器会把最关键的那条放在最后。
fn verify_note_text(failures: &[VerifyFailure], last_chance: bool) -> String {
    let mut s = String::from("## 收工前的自动检查没有通过\n\n");
    s.push_str(
        "你刚才准备收工时，系统在工作目录里跑了项目自带的检查。下面的失败是**真实的\
         退出码**，不是提醒：\n\n",
    );
    for f in failures {
        s.push_str(&format!("### {}\n```text\n", f.label));
        // 留**尾巴**：编译器的总结句和最后一条错误在末尾，掐掉它等于让模型
        // 对着一份没有结论的日志猜。
        s.push_str(&tail_chars(f.output.trim(), 12_000));
        s.push_str("\n```\n\n");
    }
    if last_chance {
        s.push_str(
            "这是最后一次自动复查。请尽力修；如果确实修不好（缺依赖、环境不对、需要\
             用户决定），最终回答里要如实说清：哪一项检查没过、关键报错是什么、你试过\
             什么。**不要把没通过的检查说成通过。**",
        );
    } else {
        s.push_str(
            "请照着报错改，改完直接给最终回答（不用重复解释过程）；系统会自动再检查一遍。\
             如果报错指向的文件这一轮根本没碰过，那可能是项目原来就有的问题——不要为了\
             让它通过去改无关文件，在最终回答里说明即可。如果是这个检查本身在这个项目里\
             跑不了（缺工具链、缺系统依赖），也说清楚是哪一种。",
        );
    }
    s
}

/// 只留最后 `max` 个字符，并明说前面省了多少。
fn tail_chars(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let skip = total - max;
    format!(
        "…（前面还有 {skip} 个字没显示）\n{}",
        s.chars().skip(skip).collect::<String>()
    )
}

/// 计划停在 blocked、用户之后又发了消息时，下一轮请求尾部补的话。
///
/// 只提醒，不替模型判断这条消息是不是真的回答了问题：用户可能只是在说
/// 「先别做」或问了个新问题。判断权留给模型，也允许它在答案仍不完整时
/// 再问一次。计划一被写回（解除 blocked 或换成新的 blocked 问题），
/// `PlanAccess::user_message_after_block` 就会变回 `false`。
const REPLY_AFTER_BLOCK_NOTE: &str = "\
## 用户在你停下来等回答之后又发了消息\n\n\
先判断这条消息是不是对计划里 blocked 问题的回答：\n\
- 是：把回答写进 `decisions`，把对应步骤改回 pending / in_progress 并去掉 `blocked`，再继续；\n\
- 不是或不完整：先按用户这条消息处理；如果仍然需要同一个答案，可以再问一次，但不要假装已经得到答复。\n\
- 用户说「选错了」「刚才那个不算」「重新列一下」：把 `decisions` 里刚写的那条选择删掉，\
不要把旧选择当成既成事实；重新把该步标成 `blocked` 再问。`checked` 里要写清已经真正\
做完、改动过什么（已经执行过的工具动作不会因为改选而撤回）。\n\
如果这条消息改变了计划状态，先调用 `kivai_plan` 写回，再继续做别的步骤。";

/// 轮内压缩的熔断状态。唯一闸门是 [`allowed`](Self::allowed)。
///
/// 不设整轮总次数：agent 本来就不限轮数，固定 2 次会让第 3 次顶穿预算时
/// 没有摘要手段。有落库口时连续失败计数住在 `AppState`（`MAX_AUTO_COMPRESS_FAILURES`），
/// 成功会自动清零；子 Agent 没有落库口，退回本地计数。压完仍超预算则停到这一轮结束。
#[derive(Default)]
struct InRunCompactionGuard {
    fail_streak: usize,
    disabled: bool,
}

/// 没有落库口（子 Agent）时的本地连续失败上限。
const INRUN_FAILURE_LIMIT: usize = 2;

impl InRunCompactionGuard {
    fn allowed(&self, sink: Option<&dyn SummarySink>) -> bool {
        if self.disabled {
            return false;
        }
        match sink {
            Some(sink) => sink.compress_failures() < crate::state::MAX_AUTO_COMPRESS_FAILURES,
            None => self.fail_streak < INRUN_FAILURE_LIMIT,
        }
    }

    /// 压缩成功：重置失败计数；压完仍超预算就关闭，交给溢出兜底
    /// （`shrink_tool_context`）。
    fn succeeded(&mut self, over_budget: bool) {
        self.fail_streak = 0;
        if over_budget {
            self.disabled = true;
        }
    }

    /// 压缩调用本身失败：有落库口时已由 `maybe_compact_turn` 记入状态，这里不重复
    /// 计数；没有落库口时按本地连续失败判断。外部配额/鉴权/模型/限流错误不计数。
    fn failed(&mut self, sink: Option<&dyn SummarySink>, kind: FailureKind) {
        if sink.is_some() || !crate::compact::counts_toward_auto_compress_breaker(kind) {
            return;
        }
        self.fail_streak += 1;
        if self.fail_streak >= INRUN_FAILURE_LIMIT {
            self.disabled = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    client: &reqwest::Client,
    ctx: TurnContext,
    model: &str,
    workspace: Option<&Workspace>,
    env: &AgentEnv<'_>,
    tx: &Channel<StreamEvent>,
    cancel: CancellationToken,
    acc: &mut Acc,
) -> Result<()> {
    let TurnContext {
        protocol,
        base_url,
        api_key,
        mut messages,
        mut origins,
        anchor_message_id,
        // 分段版本只服务于拼装和 dump；循环里只读已经渲染好的消息本身。
        prompt: _,
        // 当前持久摘要的原始正文（不含包装段）；下一次压缩作为 `previous` 续写。
        summary,
        // 历史省略说明和记忆一起在 `tail_note` 里，不再进 system。
        history_note: _,
        // 每轮会变的那几段：每条请求末尾补一条 system 消息，发完摘掉。
        mut tail_note,
        // 缓存统计的跨轮基准已经在 `run` 里交给 `acc.cache` 了。
        prev_request: _,
        // 拼装时回放正文被改写过：第一次请求的前缀和上一轮分叉，漏命中属预期。
        replay_rewrote,
        context_window,
        thinking,
        max_tokens,
        roster_tokens,
        // agent 循环只转发消息；注入清单留给抽取那边用。
        injected_deep: _,
        // 卡片选择：只在这一轮的请求尾部出现，不进历史。
        plan_choice,
        refresh_prompt,
    } = ctx;

    // 这一轮的上下文在拼装时被回放改写过（预览、整对丢或冷清理）：第一次
    // 请求和上一轮共享的前缀已经分叉，它量出来的缓存漏命中属预期。标记只吃
    // 一次，落在第一份带比较基准的请求统计上。
    if replay_rewrote {
        acc.cache.expect_prefix_change();
    }

    // 进入循环时的消息长度。溢出重试只压这个下标之后新追加的本轮工具结果，
    // 不碰 `turn::build_messages` 已经按历史预算裁过的那一段。
    let mut history_len = messages.len();

    // 当前摘要的原始正文。自动压缩成功后立刻更新，下一次压缩把它作为 `previous`
    // 续写（旧摘要折进新摘要，不丢）。持久化落库由命令层的 SummarySink 负责。
    let mut current_summary: Option<String> = summary;
    let summary_present = current_summary.is_some();
    // 「上下文用量」要把摘要从 system 里扣出来单列。直接量 `messages[1]` 那条
    // 摘要消息的正文（含最近文件/边界/继续指令），和真正发出去的完全一致。
    let mut summary_tokens = if summary_present {
        messages
            .get(1)
            .filter(|m| m.role == "system")
            .map(|m| crate::tokens::approx_tokens(&m.content))
            .unwrap_or(0)
    } else {
        0
    };
    // 当前摘要覆盖到的持久游标；后续压缩据此兜底，不把水位线往回退。
    let mut inrun_cursor: Option<crate::turn::SummaryCursor> = None;
    if origins.len() != messages.len() {
        origins.resize(messages.len(), crate::turn::MessageOrigin::Synthetic);
    }
    // 熔断：连续 2 次失败、或压完仍然超预算就停，交给溢出兜底
    // （`shrink_tool_context`）。不设整轮次数上限。
    let mut inrun_guard = InRunCompactionGuard::default();
    // 上一次请求的实测上下文基线（服务商回报的输入 token + 之后新增的估算）。
    // 首轮请求还没有服务商回报，先用和 `maybe_compact_turn` 同一条退化估算
    // 顶上——否则第一发在 `None` 下只看粗略估算，轮首就可能漏判（制图测试
    // 那一轮就是这样发出去才发现已 259k）。换工具目录、轮内压缩、溢出兜底
    // 动了消息或提示词时清掉，之后重新退回保守估算。
    let mut last_request_measure: Option<crate::compact::InRunMeasurement> = {
        let initial_tools = if env.tools.is_empty() {
            None
        } else {
            Some(env.tools.specs())
        };
        Some(crate::compact::initial_inrun_measurement(
            &messages,
            initial_tools.as_deref(),
        ))
    };

    // 「模型把工具调用写成了正文」那条识别也要看同一份名单（含 MCP）：不然
    // `mcp__x__y(...)` 被写进正文时会被当成普通回答留在历史里。
    // 这份名单**不按加载状态过滤**：未加载的工具被写进正文时，也要能被认出来。
    let tool_names = env.tools.names();
    let tool_name_refs: Vec<&str> = tool_names.iter().map(String::as_str).collect();

    // 循环**不设轮数上限**（2026-10-18 用户定）。以前这里有个 `MAX_ROUNDS = 8`，
    // 理由是「防止模型陷在列目录的循环里烧钱」。但它是一刀切：正常的自改工具任务
    // （读配置 → 读源码 → 改 → 验证）本来就要十几轮，截断的结果是回答停在半句话处
    // ——用户看到的像是「连接断开」，实际上只是被硬停了。
    //
    // 停下来的条件因此只有三种（第四种是进程退出）：模型这一轮不再调工具（最终回答，
    // 下面 `return`）、用户按 Esc / 点停止（`cancel`）、provider 报错（`?` 冒出去）。
    // 模型真的跑飞了，用户随时按 Esc 就能停；这比替每一轮判断「够不够了」更诚实。
    // 代价是它可能花掉很多 token，这一点由用户自己看着办。
    let mut round = 0usize;
    // 整轮共用一个图片缓冲：新图都收进来，上下文里超出窗口的旧图由
    // `age_tool_images` 换成文字占位；生成图另有整轮硬上限。
    let images = ImageBuffer::default();
    // 收尾核对最多补两轮（用户 2026-11-18 定的默认值）。它防的是「计划里还有
    // 没做的步骤，模型却已经开始收尾」；不设这个上限，模型钻牛角尖时会把
    // 「计划没更新」当成一个永远解不完的任务。
    let mut plan_checks = 0usize;
    // 下一轮请求尾部要补的核对提示。和进度提醒一样只活一次请求。
    let mut plan_check: Option<String> = None;
    // 这一轮**真正执行过**会改文件的工具吗（被拒绝的不算）。没有的话收工前不验证：
    // 只是读文件、查资料的轮次跑一遍 `cargo check` 没有意义。
    let mut mutated = false;
    // 自动验证已经失败过几次。失败后提示一直挂在请求尾部，直到这一轮收工——
    // 模型中途去调工具时，下一轮请求它还得记得「检查还没过」。
    let mut verify_rounds = 0usize;
    let mut verify_note: Option<String> = None;
    // 工具目录版本：`kivai_load` 在轮内加载新组后，下一轮请求前要重拼系统头，
    // 这样工具数组、提示词里的索引行和下一轮重建的头保持同一份状态。
    let mut tools_revision = env.tools.catalog().map(|c| c.revision()).unwrap_or(0);
    loop {
        // 每轮开头检查一次取消。工具执行期间的检查在工具自己肚子里（见 ToolCtx）。
        if cancel.is_cancelled() {
            break;
        }

        if let Some(catalog) = env.tools.catalog() {
            let revision = catalog.revision();
            if revision != tools_revision {
                tools_revision = revision;
                if let Some(refresh) = &refresh_prompt {
                    let (head, tail) = refresh();
                    if let Some(first) = messages.first_mut()
                        && first.role == "system"
                    {
                        first.content = head;
                    }
                    tail_note = tail;
                    // 系统头/尾部提示换了，上一次的实测基线包含旧提示词，作废。
                    last_request_measure = None;
                }
            }
        }

        // 工具声明每轮重算一次：`kivai_load` 在上一轮加载的组，这一轮必须马上
        // 出现在请求里。**一个都没有就不带**：带了的话模型会去调，然后每一个都被拒，
        // 白白烧掉几轮。
        //
        // 这个 Vec 只需活到 `chat_stream` 返回（请求体借用它），所以放在循环里。
        let tools: Option<Vec<ToolSpec>> =
            if env.tools.is_empty() { None } else { Some(env.tools.specs()) };

        // 第一轮是普通对话，报「第 1 轮」只会让人以为出错了。从第二轮开始才有意义
        // ——那时候界面上正等着工具跑，最需要一个「还在动」的信号。
        if round > 0 {
            let _ = tx.send(StreamEvent::ToolRound { index: round + 1 });
        }

        // 这一轮请求**末尾**要补的 system 提示。放进一个 Vec、发请求时追加、
        // 拿回响应就摘掉，原因有两个：
        //
        // 1. 它们只活这一次请求：不写库、不进下一轮上下文，压缩也拿不走；
        // 2. 上下文溢出时要在**同一轮**重发（见下面 `ChatStream` 那段的
        //    `compact_retried` / `shrink_retried`），重发时这份提示得原样补回去。
        //
        // 顺序是「记忆/历史说明 → 进度提醒 → 计划事实 → 收尾核对 → 验证」。
        // 记忆那段放最前：它按轮稳定（同一轮里每次请求都是同一份），放在尾部
        // 只影响最后几百 token，不会打断 system + 工具的跨轮前缀。
        let mut tail: Vec<ChatMessage> = Vec::new();
        if let Some(text) = &tail_note {
            tail.push(ChatMessage::system(text.clone()));
        }
        if let Some(text) = progress_nudge(round) {
            tail.push(ChatMessage::system(text));
        }
        // 当前计划：**每一轮**都放在请求最末尾。它不落库、只活这一次请求。
        let plan_block = env.plan.and_then(|p| p.context_block());
        if let Some(text) = &plan_block {
            tail.push(ChatMessage::system(text.clone()));
        }
        // 计划停在 blocked，用户之后又发了消息：提醒模型先判断这条消息是不是
        // 回答，是就先写回 `decisions` 并解除 blocked 再继续。只提醒，不替它
        // 判断，也不自动改计划——用户可能只是在说「先别做」。
        let reply_after_block = env.plan.is_some_and(|p| p.user_message_after_block());
        if reply_after_block {
            tail.push(ChatMessage::system(REPLY_AFTER_BLOCK_NOTE));
        }
        // 用户刚从卡片上选了某一项：告诉模型选了什么、接下来直接做。它只活
        // 这一轮请求，和计划块一样每轮重新追加（工具轮次之后模型仍然记得）。
        if let Some(text) = &plan_choice {
            tail.push(ChatMessage::system(text.clone()));
        }
        let check = plan_check.take();
        if let Some(text) = &check {
            tail.push(ChatMessage::system(text.clone()));
        }
        // 验证没过时它排在最后：离模型这次输出最近，而且一旦通过就随本轮一起收工。
        if let Some(text) = &verify_note {
            tail.push(ChatMessage::system(text.clone()));
        }

        // 轮内自动压缩（用户 2026-12-03 定）：全量回放让请求在轮内就能越过窗口，
        // 不能等用户发下一条消息才压。这里在每一轮请求发送前检查，超了就把本轮
        // 较早的执行记录折成摘要；成功且通过游标校验后立刻落库。
        if inrun_guard.allowed(env.summary_sink) {
            match crate::compact::maybe_compact_turn(
                client,
                protocol,
                &base_url,
                &api_key,
                model,
                &mut messages,
                &mut origins,
                &anchor_message_id,
                inrun_cursor.as_ref(),
                env.summary_sink,
                env.read_state,
                &tail,
                tools.as_deref(),
                current_summary.as_deref(),
                context_window,
                max_tokens,
                last_request_measure,
                false,
                &cancel,
                tx,
            )
            .await
            {
                Ok(crate::compact::InRunAction::Compacted(done)) => {
                    current_summary = Some(done.summary);
                    summary_tokens = done.tokens;
                    inrun_cursor = done.cursor;
                    inrun_guard.succeeded(done.over_budget);
                    // 压缩后的请求是新上下文，不和压缩前的 prompt 比漏命中。
                    acc.cache.reset();
                    // 替换后 `messages[0]` 是 system、`[1]` 是摘要；溢出兜底
                    // 只应压这一轮的工具结果，从这里往后。
                    history_len = 1;
                    // 消息被重建，旧实测基线不再对应当前请求。
                    last_request_measure = None;
                }
                // 零成本 L2 已经把重复/失效的工具结果换掉、够回预算：不再摘要。
                // 请求消息已被原地替换，`history_len` 不变，读文件去重仍然有效
                // （每条路径的最新成功读取永远保留）。
                Ok(crate::compact::InRunAction::Slimmed) => {
                    last_request_measure = None;
                }
                Ok(crate::compact::InRunAction::None) => {}
                Err(e) => {
                    if cancel.is_cancelled() {
                        return Err(e);
                    }
                    eprintln!("[agent] 轮内压缩跳过：{e}");
                    inrun_guard.failed(env.summary_sink, e.failure_kind());
                }
            }
        }

        // 记**最近一次请求**的构成：上下文用量要反映真正发出去的那一份，包括
        // 本轮已经追加的工具结果和轮内摘要。溢出重发之后重算（在循环里做）。
        let mut request_breakdown: Option<ContextBreakdown>;

        // 发请求。**上下文溢出**要在同一轮重发一次：把本轮所有工具结果压到头尾
        // （包括最新那一轮）再试。这一步是安全的——重发的只是「请求」，上一轮
        // 工具**没有**再执行一遍，不会有副作用。
        //
        // 溢出兜底分两步：先试轮内压缩（按原子单元把较早的执行记录折成摘要，
        // 保留的现场比硬削多），压不动再退回「把所有工具结果削到 4k token」。
        // 两步各只试一次；第一轮（`round == 0`）没有工具结果可压，溢出交给
        // 命令层处理。
        let mut compact_retried = false;
        let mut shrink_retried = false;
        // 这一轮真正要发请求了，记一次。放在溢出重发循环外：同轮重发不另算一轮。
        acc.rounds += 1;
        let outcome = loop {
            messages.extend(tail.iter().cloned());
            request_breakdown = Some(context_breakdown(
                &messages,
                tools.as_deref(),
                summary_tokens,
                roster_tokens,
            ));
            // 每轮新建一个收口器：块号从 `acc.next_block` 接着编，跨轮不撞号。
            // provider 只往这里发规范化内容事件，界面事件和段落都从这里出。
            let mut stream = SegmentStream::new(acc.next_block, tx);
            let res = provider::chat_stream_collect(
                client,
                protocol,
                ChatRequest {
                    base_url: &base_url,
                    api_key: crate::turn::opt_key(&api_key),
                    model,
                    messages: &messages,
                    thinking,
                    tools: tools.as_deref(),
                    context_window: Some(context_window),
                    max_tokens,
                },
                &mut stream,
                cancel.clone(),
            )
            .await;
            let (segments, next_block) = stream.finish();
            // 先摘掉再判断：出错时 `messages` 虽然会跟着 `run_inner` 一起丢掉，
            // 但这里保持「请求体里有什么、函数里就有什么」的对称。
            for _ in 0..tail.len() {
                let _ = messages.pop();
            }
            match res {
                // 流内错误现在也能认出上下文溢出了。但那种溢出可能发生在**已经
                // 吐了内容之后**：重发会和界面上已经显示的内容重复。所以只有
                // 一个段落都没收到时才允许压缩重发；HTTP 400 的溢出天然满足。
                Err(e)
                    if segments.is_empty()
                        && (!compact_retried || !shrink_retried)
                        && e.failure_kind() == FailureKind::ContextOverflow =>
                {
                    if !compact_retried {
                        compact_retried = true;
                        if inrun_guard.allowed(env.summary_sink) {
                            match crate::compact::maybe_compact_turn(
                                client,
                                protocol,
                                &base_url,
                                &api_key,
                                model,
                                &mut messages,
                                &mut origins,
                                &anchor_message_id,
                                inrun_cursor.as_ref(),
                                env.summary_sink,
                                env.read_state,
                                &tail,
                                tools.as_deref(),
                                current_summary.as_deref(),
                                context_window,
                                max_tokens,
                                last_request_measure,
                                true,
                                &cancel,
                                tx,
                            )
                            .await
                            {
                                Ok(crate::compact::InRunAction::Compacted(done)) => {
                                    eprintln!(
                                        "[agent] 第 {round} 轮上下文溢出，整理较早的内容后重发：{e}"
                                    );
                                    current_summary = Some(done.summary);
                                    summary_tokens = done.tokens;
                                    inrun_cursor = done.cursor;
                                    inrun_guard.succeeded(done.over_budget);
                                    // 溢出后的轮内压缩同样是新上下文（ReadState
                                    // 的失效与回摆已由 maybe_compact_turn 统一处理）。
                                    acc.cache.reset();
                                    history_len = 1;
                                    last_request_measure = None;
                                    continue;
                                }
                                Ok(crate::compact::InRunAction::Slimmed) => {
                                    eprintln!(
                                        "[agent] 第 {round} 轮上下文溢出，L2 削掉重复/失效的工具结果后重发：{e}"
                                    );
                                    last_request_measure = None;
                                    continue;
                                }
                                Ok(crate::compact::InRunAction::None) => {}
                                Err(err) => {
                                    if cancel.is_cancelled() {
                                        return Err(err);
                                    }
                                    eprintln!(
                                        "[agent] 溢出后的自动压缩没成，改用工具结果兜底：{err}"
                                    );
                                    inrun_guard.failed(env.summary_sink, err.failure_kind());
                                }
                            }
                        }
                    }
                    // 第 0 轮没有本轮工具结果可压（也不该改历史回放）；压缩都
                    // 没救回来就把原始溢出报给用户，不再白白重发同一份请求。
                    if !shrink_retried && round > 0 {
                        eprintln!(
                            "[agent] 第 {round} 轮上下文溢出，压掉工具结果后重发一次：{e}"
                        );
                        shrink_tool_context(&mut messages[history_len..]);
                        // 工具结果被压成了头尾：读过的文件正文不一定原样还在，
                        // 去重先失效（内容留着，压缩后重新摆进 system 时再用）。
                        if let Some(rs) = env.read_state {
                            rs.mark_all_stale();
                        }
                        last_request_measure = None;
                        shrink_retried = true;
                        continue;
                    }
                    break (Err(e), segments, next_block);
                }
                other => break (other, segments, next_block),
            }
        };
        let (outcome, segments, next_block) = outcome;
        acc.next_block = next_block;
        let mut outcome = match outcome {
            Ok(o) => o,
            Err(e) => {
                // 流已经吐出来的段落照样留下：半截回答也要按真实顺序显示和落库。
                acc.push_partial_segments(segments);
                return Err(e);
            }
        };
        if let Some(breakdown) = request_breakdown {
            outcome.stats.context_breakdown = Some(breakdown);
        }
        // 记下这一次成功请求的实测基线：服务商回报的输入 token、此刻 messages
        // 的长度（tail 已摘掉），以及这次请求尾部的估算量。下一轮请求前用它
        // 加新增消息和尾部差，而不是把整份 messages 重新粗估一遍。
        if let Some(ctx) = outcome.stats.context_tokens
            && ctx > 0
        {
            last_request_measure = Some(crate::compact::InRunMeasurement {
                context_tokens: ctx as usize,
                since: messages.len(),
                tail_tokens: crate::tokens::messages_tokens(&tail),
            });
        }

        // 正文先过一遍「模板残渣」清理（实测原文见 `provider::strip_template_debris`）。
        // 它只吃「围栏里只剩 `}` 和 `</tool_call>`」的那种块，别的一个字不动。
        //
        // 为什么要清：那种块**常常是没有闭合的围栏**，于是 markdown 会把这一轮后面
        // 整段正常回答渲染成代码块；而且它会被原样回灌给模型（下面那个
        // `messages.push`），模型看见自己上一条吐的是模板，下一轮更爱照抄一遍。
        //
        // 下面认模板调用用的是**原文** `outcome.text`——认完了才轮到清理，
        // 免得将来清理规则放宽之后，把能认出来的形状先洗掉了。
        let text = provider::strip_template_debris(&outcome.text);
        let thinking_text = outcome.thinking_text();
        // 截断提示要看这一次请求的 usage（思考有没有吃光输出预算），
        // `outcome.stats` 马上要移进 `push_round`，先在这里算好。
        let truncation_note = provider::truncated_note_for(outcome.finish, Some(&outcome.stats));
        let pushed = acc.push_round(
            &text,
            &thinking_text,
            outcome.stats,
            segments,
            outcome.finish,
        );

        // 用户在这一轮流式输出中途按了停止。半截正文已经记进 `acc`，这一轮的
        // 工具调用**一个都不执行**——最后一个调用可能只流了半截参数，解析出来
        // 也不是模型的本意。直接收工，交给命令层把半截回答落库。
        if cancel.is_cancelled() {
            break;
        }

        // 这一轮**没说完**：撞到长度上限，或者被内容审核拦下。
        //
        // 两种都不能当最终回答（`FinishReason::is_truncated` 的说明），
        // 更不能执行这一轮的工具调用：`length` 可能正好断在工具参数中间，
        // 执行一份残缺的调用等于按半句话动手。
        //
        // 正文已经 `push_round` 进去了——那半截是真的，用户看得到，也要落库；
        // 这里只补一句「它不完整」，并结束这一轮。
        if let Some(note) = truncation_note {
            acc.error = Some(note);
            break;
        }

        if outcome.tool_calls.is_empty() {
            // 没有工具调用 = 这一轮就是最终回答。收工。
            //
            // 但先看两件事，它们是**一对**（一个是「想调但调不出来」，一个是「没调却说调了」）：
            //
            // 一、有一类模型**不认 API 级的 `tools`**，却还是想调工具——它按训练时的
            // 模板把调用写进了正文（`{{"name": "kivai_read_file", …}}`，实测原文记在
            // `provider::text_shaped_tool_call` 上）。那时候 `tool_calls` 是空的、
            // 正文却不是一个回答，今天会把那串模板原样显示给用户，看起来就像它答了
            // 一堆乱码。认出来之后**只认、不执行**（那条理由里有一条是安全：
            // 执行正文里的「调用」等于绕开 `policy` 那道白名单），这里只记一笔，
            // 并把那一轮的正文撤掉。
            //
            // 二、另一种失手：模型**把工具结果也写成了正文**（实测原文见
            // `provider::text_shaped_tool_result`）。这一类的正文**不能撤**：
            // 那串假结果后面常常还跟着一段真回答，撤掉就是删用户的内容。
            // 所以只记一笔，让调用方去提醒「上面那段不是工具给的」。
            let mut shaped_call = false;
            if let Some(tool) =
                provider::text_shaped_tool_call(&outcome.text, &tool_name_refs)
            {
                shaped_call = true;
                acc.text_tool_call = Some(TextToolCall {
                    tool,
                    excerpt: flat_excerpt(&outcome.text),
                });
                // 刚推进去的就是这一段——但**按 `push_round` 的返回值来判断**，
                // 不再无条件 `pop`。
                //
                // 上面那行清理能让一整轮正文变成空的（这一轮只吐了一块残渣围栏时），
                // 那时候 `push_round` 什么都没推，无条件 `pop` 删掉的就是**上一轮**的
                // 真回答，而症状是「回答里少了一段」——很难往这儿查。
                // 也可以论证「能认出来就说明清理没把它洗掉，所以一定推进去了」，
                // 但那是另一处的规则决定的，将来放宽清理就得回来重推一遍这个结论。
                //
                // 统计**留在原地**：请求真发出去了、token 真花掉了，抹掉它只会让
                // 这一轮的账对不上。
                if pushed {
                    acc.drop_last_round_text();
                }
            } else if let Some(tool) =
                provider::text_shaped_tool_result(&outcome.text, &tool_name_refs)
            {
                acc.text_tool_result = Some(FakeToolResult {
                    tool,
                    excerpt: flat_excerpt(&outcome.text),
                });
            }

            // 收尾核对：计划里还有没落定的步骤，就不能让这一轮悄悄结束。
            //
            // 四种情况**不拦**：
            // - 模型把调用写成了正文（它根本没有可用的工具调用能力，再多问一轮也
            //   只会得到同样一串模板）；
            // - 有一步在等用户回答（blocked）——那本来就是一次合法的「停下来问」；
            // - 已经核对过两轮（用户定的上限）；
            // - 这个会话还有后台子 Agent 在跑：计划里的 in_progress 是「等执行者
            //   回来」，这时候再催模型只会多出两轮没用的对白。
            //
            // 拦的方式是把这一轮的正文压回上下文，再在下一轮请求末尾补一条
            // 核对提示。前一段正文**已经流给用户看了**：这是这道闸门明知的代价，
            // 换来的是「说完成了但计划里没做」不会就这么过去。模型改完计划后，
            // 新的最终回答会接在后面。
            if !shaped_call
                && plan_checks < PLAN_CHECK_MAX_ROUNDS
                && let Some(plan) = env.plan
                && !plan.has_running_executor()
                && let Some(check_state) = plan.finish_check()
                && check_state.blocked.is_none()
            {
                plan_checks += 1;
                messages.push(ChatMessage {
                    role: "assistant".into(),
                    content: text.clone(),
                    images: Vec::new(),
                    tool_calls: None,
                    tool_call_id: None,
                    // 这一轮也是同一段工具循环里的 assistant 消息，思考模式下
                    // 同样要把推理原样带回去（DeepSeek 的要求）。
                    thinking: outcome.thinking.clone(),
                });
                origins.push(crate::turn::MessageOrigin::Synthetic);
                plan_check = Some(plan_check_note(&check_state));
                // 这也是实打实发出去的一轮，轮次和进度提醒都要算上。
                round += 1;
                continue;
            }

            // 收工前的自动验证：这一轮真改过文件、模型也说完了，替它跑一遍项目
            // 自带的检查。**计划核对优先**——上一段可能刚让它补计划，那时还没到
            // 「代码改没改对」这一步。
            //
            // 只有改过文件才跑：只读的轮次（查资料、看目录）跑 `cargo check`
            // 没有意义，而且会平白让每一轮都慢几十秒。
            if !shaped_call
                && mutated
                && verify_rounds < VERIFY_MAX_ROUNDS
                && let Some(verifier) = &env.verify
                && let Some(ws) = workspace
            {
                let _ = tx.send(StreamEvent::Status {
                    text: "正在自动检查这一轮的改动…".into(),
                });
                let failures = verifier.verify(ws, &cancel).await;
                let _ = tx.send(StreamEvent::Status { text: String::new() });
                // 用户可能在检查跑的时候按了停止。不再往下走，也不再补提示。
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if !failures.is_empty() {
                    verify_rounds += 1;
                    // 和计划核对同一种做法：把这一轮正文压回上下文，理由也一样
                    // （模型下一轮得知道自己刚才说了什么），代价也一样（这段话
                    // 已经流给用户看了）。
                    messages.push(ChatMessage {
                        role: "assistant".into(),
                        content: text.clone(),
                        images: Vec::new(),
                        tool_calls: None,
                        tool_call_id: None,
                        thinking: outcome.thinking.clone(),
                    });
                    origins.push(crate::turn::MessageOrigin::Synthetic);
                    verify_note = Some(verify_note_text(
                        &failures,
                        verify_rounds >= VERIFY_MAX_ROUNDS,
                    ));
                    round += 1;
                    continue;
                }
            }
            return Ok(());
        }

        // 助手这轮消息（含 tool_calls）要压进上下文：下一轮模型得看到自己刚才说了
        // 什么、调了什么，否则它会重复调同一个工具。
        //
        // 正文可能是空的（模型一个字不说就去调工具，这很常见），那也照样压——
        // 少了这条，后面那些 `role="tool"` 的结果就没有「谁问的」可以依附了。
        //
        // 压的是**清理过的** `text`（不是 `outcome.text`）：让模型看见一个干净的
        // 「我刚才说了什么」，而不是自己那坨模板残渣——它看见什么就爱学什么，
        // 把残渣喂回去等于替它把模板又教了一遍。
        // 实时 wire 调用 id：用提前生成的行 id + 本轮序号拼成全局唯一 id，和
        // 取回句柄 `ar_…` 一样在第一发起就定终值。这样下一轮的逐字回放能沿用同一
        // id，Ollama 的 `call_{idx}` 跨轮重复、适配层去重映射漂移也不会再出现。
        let wire_enabled = env.turn_sink.is_some() && !acc.tool_turn_row_id.is_empty();
        let wire_round = acc.wire_round_seq;
        acc.wire_round_seq += 1;
        let wire_ids: Vec<String> = outcome
            .tool_calls
            .iter()
            .enumerate()
            .map(|(ci, call)| {
                if wire_enabled {
                    format!("call_{}_{}_{}", acc.tool_turn_row_id, wire_round, ci)
                } else {
                    call.id.clone()
                }
            })
            .collect();
        let assistant_wire_content = text.clone();
        let assistant_wire_thinking = outcome.thinking.clone();
        let assistant_msg_index = messages.len();
        messages.push(ChatMessage {
            role: "assistant".into(),
            content: text.clone(),
            images: Vec::new(),
            tool_calls: Some(
                outcome
                    .tool_calls
                    .iter()
                    .zip(wire_ids.iter())
                    .map(|(call, id)| crate::domain::ToolCall {
                        id: id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .collect(),
            ),
            tool_call_id: None,
            // DeepSeek 思考模式：这一轮带 tool_calls 的 assistant 消息必须把推理
            // 原样带回，否则下一次请求直接 400（空串也要带）。
            thinking: outcome.thinking.clone(),
        });
        origins.push(crate::turn::MessageOrigin::Synthetic);

        // 这一轮工具取回的图**先攒着**，等所有 tool 结果都落完再补一条 user 消息。
        //
        // 不能像以前那样每次调用后立刻插一条带图 user：模型一次给多个 tool_calls 时
        // （比如同时读几张图），那条 user 会夹在两个 tool 结果中间。DeepSeek 会直接
        // 400：「An assistant message with 'tool_calls' must be followed by tool
        // messages responding to each 'tool_call_id'」。两家协议都要求
        // assistant(tool_calls) 后面先把**每一个**调用都回完，才允许出现别的角色；
        // 而图片只能挂在 user 消息上（OpenAI 的 `tool` 角色只收文本，Ollama 的
        // `images` 也只认 user）。所以顺序只能是：全部 tool 结果 → 一条带图 user。
        let mut round_image_parts: Vec<crate::domain::ImagePart> = Vec::new();
        let mut round_image_captions: Vec<String> = Vec::new();
        let mut round_image_tools: Vec<String> = Vec::new();
        // 这一批**真正执行过**的调用，给 `tool_replay` 落库。取消掉的那几个不进来：
        // 它们没有结果，回放时会出现悬空调用。
        let mut round_calls: Vec<ReplayCall> = Vec::new();
        let mut round_dropped: Vec<ReplayCall> = Vec::new();
        let mut round_files: Vec<RoundFile> = Vec::new();
        let mut round_overrides: Vec<ReplayOverride> = Vec::new();
        // 这一条助手消息派出的全部工具结果先攒着：整批落完之后再按合计预算
        // 收一次（见 `mask_round_tool_results`），然后按原顺序推进 `messages`。
        let mut round_tool_msgs: Vec<(ChatMessage, String)> = Vec::new();

        // 同一轮里**连续的一段**只读工具可以并发跑：模型一次派四个 `kivai_read_file`
        // 时，用户不用等它们一个接一个。夹在中间的任何「要确认 / 要写」的调用都会
        // 截断这一段——并行只改变等待方式，不改变「先读后写」的意图。
        //
        // 结果仍然按调用顺序吸收：事件里的顺序可以是完成顺序（并行本来就是
        // 谁先回谁先报），但落进 `messages` 的 `tool` 消息、回放和轨迹必须稳定，
        // 否则同一段对话每次重放看到的顺序都不一样。
        let calls = &outcome.tool_calls;
        let mut at = 0;
        while at < calls.len() {
            // 上一个工具跑完时用户可能已经按了停止：后面的调用不再派发。
            // 已经跑过的保留结果，没跑的连 `ToolCall` 事件都不发。
            if cancel.is_cancelled() {
                break;
            }

            let mut end = at + 1;
            if parallel_safe(&calls[at], env) {
                while end < calls.len() && parallel_safe(&calls[end], env) {
                    end += 1;
                }
            }

            let results = if end - at == 1 {
                vec![execute_one(&calls[at], workspace, env, cancel.clone(), tx, &images).await]
            } else {
                join_all(calls[at..end].iter().map(|call| {
                    execute_one(call, workspace, env, cancel.clone(), tx, &images)
                }))
                .await
            };

            for (offset, (call, out)) in calls[at..end].iter().zip(results).enumerate() {
                let call_index = at + offset;
                let ToolOutput {
                    context_body,
                    full_body,
                    truncated,
                    shots,
                    trace,
                } = out;

                // 这一条是否参与归档回放：取回归档本身、空名字、超长参数的调用都不进
                // `rounds`（防止「有调用没结果」或塞进半截 JSON），但实时请求照常发。
                let storable = call.name != crate::tools::archive::NAME
                    && !call.name.trim().is_empty()
                    && call.arguments.chars().count()
                        <= crate::tool_replay::REPLAY_ARGUMENTS_MAX_CHARS;

                // 本轮中途可取回的句柄。能归档的调用直接用行 id 预分配的最终
                // `ar_…` 句柄——实时句柄和下一轮回放逐字一致；子 Agent/未落库
                // 的轮次句柄留空。
                let live_id = if acc.store_enabled && storable {
                    crate::tool_replay::archive_id(
                        &acc.tool_turn_row_id,
                        acc.stored_round_seq,
                        round_calls.len(),
                    )
                } else {
                    String::new()
                };

                // 收工前要不要验证，看这一轮**真的动过**文件没有。被拒绝（开关
                // 关着、用户没允许）的调用什么都没改，不该拿它当「改过」去跑检查。
                // 失败（`Failed`）算：它可能已经写了一半。
                let mutates = trace.outcome != ToolOutcome::Denied
                    && env
                        .tools
                        .find(&call.name)
                        .is_some_and(|tool| tool.mutates_files());
                if mutates {
                    mutated = true;
                }

                // 参数超长的调用不参与回放（截一半的 JSON 会让模型误判当时调了
                // 什么），但这一轮照常执行、照常落轨迹。
                // 取回归档本身不落归档：原文已经在库里了，再存一份既占体积，又会让
                // 下一轮的元数据变成「调过 kivai_tool_result、结果是一段归档」——
                // 对「当时看到了什么」没有帮助。
                if storable {
                    let first_in_round = round_calls.is_empty();
                    round_calls.push(ReplayCall {
                        // 实时发的 wire id：下一轮回放原样沿用，不走旧的重写路径。
                        id: wire_ids[call_index].clone(),
                        ui_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        // 截断过的结果只把模型看到的有界版本落进轮次；原文另存文件。
                        result: if truncated {
                            context_body.clone()
                        } else {
                            full_body.clone()
                        },
                        source: trace.source,
                        outcome: Some(trace.outcome),
                        summary: trace.summary.clone(),
                        result_chars: full_body.chars().count(),
                        archive_id: live_id.clone(),
                        // 工具正文要等整批掩码跑完才知道最终字节，先占位后回填。
                        wire: wire_enabled.then(|| crate::tool_replay::ReplayWire {
                            content: String::new(),
                            assistant_content: first_in_round
                                .then(|| assistant_wire_content.clone()),
                            assistant_thinking: if first_in_round {
                                assistant_wire_thinking.clone()
                            } else {
                                None
                            },
                        }),
                    });
                } else if !call.name.trim().is_empty()
                    && call.name != crate::tools::archive::NAME
                {
                    // 参数超长的调用不进 `rounds`，但留一行元数据。
                    round_dropped.push(crate::tool_replay::dropped_metadata(ReplayCall {
                        id: wire_ids[call_index].clone(),
                        ui_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        result: String::new(),
                        source: trace.source,
                        outcome: Some(trace.outcome),
                        summary: trace.summary.clone(),
                        result_chars: full_body.chars().count(),
                        archive_id: String::new(),
                        wire: None,
                    }));
                }

                // 截断结果的原文先落文件：轮次里只留模型看到的有界版本。
                if truncated && !live_id.is_empty() {
                    round_files.push(RoundFile {
                        archive_id: live_id.clone(),
                        body: full_body.clone(),
                    });
                }

                acc.traces.push(trace);

                let mut context_body = context_body;
                if truncated {
                    let handle = (!live_id.is_empty()).then_some(live_id.as_str());
                    context_body.push_str(&crate::tool_replay::truncation_footer(handle));
                }

                round_tool_msgs.push((
                    ChatMessage {
                        role: "tool".into(),
                        content: context_body,
                        images: Vec::new(),
                        tool_calls: None,
                        // 指回是哪一次调用；wire id 与助手消息里声明的一致。
                        tool_call_id: Some(wire_ids[call_index].clone()),
                        thinking: None,
                    },
                    live_id,
                ));

                if !shots.visible.is_empty() {
                    if !round_image_tools.iter().any(|name| name == &call.name) {
                        round_image_tools.push(call.name.clone());
                    }
                    round_image_captions
                        .extend(shots.visible.iter().map(|i| i.caption.clone()));
                    round_image_parts.extend(shots.visible.iter().map(CapturedImage::to_part));
                    acc.images.extend(shots.visible);
                }
                // 生成图**只落库/显示**，不拼进 messages。很多对话模型不收图片输入；
                // 回灌会让整轮 400，恰好破坏「媒体走不通就继续普通对话」。
                acc.images.extend(shots.generated);
            }

            at = end;
        }

        // 一条助手消息一次派出很多工具时，单条限长挡不住合计体积。整批落完后按
        // 合计预算收一次：超了就把最旧的换成「开头预览 + 取回句柄」，最新那条
        // 保留全文。零模型成本的掩码，不是删除——原文在本轮归档里，随时可取回。
        let masked = mask_round_tool_results(
            &mut round_tool_msgs,
            round_tool_results_budget(context_window, max_tokens),
        );
        if !masked.is_empty() {
            // 被换成预览的那几条可能正是读文件的结果：正文不再完整，去重先失效，
            // 再读同一个文件时照常给全文而不是「没变，见前文」。
            if let Some(rs) = env.read_state {
                rs.mark_all_stale();
            }
            eprintln!(
                "[agent] 第 {round} 轮工具结果合计超出预算，{} 条较早结果换成预览（可取回）",
                masked.len()
            );
            // 只冻结能落进 `round_calls` 的调用：参数超长、`kivai_tool_result`
            // 这类不归档的调用没有 `ar_…` 句柄，替换文本里的句柄会失效。
            let live: std::collections::HashSet<&str> = round_calls
                .iter()
                .map(|call| call.archive_id.as_str())
                .collect();
            round_overrides.extend(masked.into_iter().filter(|o| live.contains(o.archive_id.as_str())));
        }
        // wire 快照回填：只有整批调用全部进了 `rounds` 才逐字还原（缺一条就会
        // 出现助手声明与工具结果对不齐）；否则整轮退回旧回放路径。
        let wire_complete = wire_enabled && round_calls.len() == calls.len();
        if wire_complete {
            let contents: std::collections::HashMap<&str, &str> = round_tool_msgs
                .iter()
                .map(|(message, _)| {
                    (
                        message.tool_call_id.as_deref().unwrap_or(""),
                        message.content.as_str(),
                    )
                })
                .collect();
            for call in &mut round_calls {
                let content = contents
                    .get(call.id.as_str())
                    .map(|text| (*text).to_string());
                match (&mut call.wire, content) {
                    (Some(wire), Some(content)) => wire.content = content,
                    _ => call.wire = None,
                }
            }
        } else {
            for call in &mut round_calls {
                call.wire = None;
            }
        }
        // 定稿轮先落库（文件先写、轮次后追加），再进入下一次模型请求。
        let mut saved_round_seq: Option<i64> = None;
        if let Some(sink) = env.turn_sink
            && acc.store_enabled
            && (!round_calls.is_empty() || !round_dropped.is_empty())
        {
            let seq = acc.stored_round_seq as i64;
            let saved = sink.save_round(
                &acc.tool_turn_row_id,
                RoundPersist {
                    round: ReplayRound { calls: round_calls },
                    dropped: round_dropped,
                    overrides: round_overrides,
                    files: round_files,
                },
            );
            if saved {
                acc.stored_round_seq += 1;
                saved_round_seq = Some(seq);
            } else {
                // 这一轮没落上就停用存储，免得后面复用同一个轮次序号/句柄。
                acc.store_enabled = false;
            }
        }
        let tool_msg_count = round_tool_msgs.len();
        messages.extend(round_tool_msgs.into_iter().map(|(message, _)| message));
        origins.extend(std::iter::repeat_n(
            crate::turn::MessageOrigin::Synthetic,
            tool_msg_count,
        ));
        if let Some(seq) = saved_round_seq
            && !anchor_message_id.is_empty()
        {
            let end = (assistant_msg_index + 1 + tool_msg_count).min(origins.len());
            for origin in &mut origins[assistant_msg_index..end] {
                *origin = crate::turn::MessageOrigin::ToolRound {
                    anchor: anchor_message_id.clone(),
                    seq,
                };
            }
        }

        // 整批工具结果都落完之后，才补带图的那条 user 消息。正文只交代「这是谁
        // 取回的」，工具结果本身就在上面那些 tool 消息里。
        let had_tool_images = !round_image_parts.is_empty();
        push_tool_images(
            &mut messages,
            &round_image_tools,
            &round_image_captions,
            round_image_parts,
        );
        if had_tool_images {
            origins.push(crate::turn::MessageOrigin::Synthetic);
        }

        // 上下文里的工具图只留最近的一批：新图照收，更早的换成文字占位。
        // 放在整批工具结果和带图消息都落完之后，下一步就是发下一次请求。
        age_tool_images(&mut messages[history_len..]);

        // 这一轮的工具都执行完了。模型下一轮会看到全部结果；如果它不再调工具，
        // 上面那条 `return Ok(())` 就把最终回答交出去了。
        round += 1;
    }

    // 走到这里只有一种可能：用户取消了。provider 出错会走 `?` 直接冒错，
    // 模型不调工具会在上面 `return`。所以这里什么都不用补，把已经跑出来的交出去。
    Ok(())
}

/// 把这一轮工具取回的图片补成**一条** user 消息。
///
/// 调用点必须在**整批** `role="tool"` 结果都推进 `messages` 之后：两家协议都要求
/// assistant(tool_calls) 后面先把每个 `tool_call_id` 回完，中间不能夹别的角色；
/// 而图片只能挂在 user 消息上（见 `ChatMessage.images` 的说明）。以前是每次调用后
/// 立刻插一条，模型一次给多个 tool_calls、前一个又刚好取回图时，那条 user 就夹在了
/// 两个 tool 结果中间——DeepSeek 会直接 400，整轮回答跟着丢。
fn push_tool_images(
    messages: &mut Vec<ChatMessage>,
    tools: &[String],
    captions: &[String],
    parts: Vec<crate::domain::ImagePart>,
) {
    if parts.is_empty() {
        return;
    }
    let names = tools
        .iter()
        .map(|name| format!("「{name}」"))
        .collect::<String>();
    messages.push(ChatMessage::user_with_images(
        format!(
            "{TOOL_IMAGE_PREFIX}{names}刚取回的图片：{}。请直接看。）",
            captions.join("；")
        ),
        parts,
    ));
}

/// 执行**一次**工具调用，返回「回灌给模型的文本」「这次取回的图片」和
/// 「给人看的轨迹」。
///
/// 单独抽出来是为了能离线测（见本模块测试）：从注册表到白名单到确认到工具本体这条
/// 路径上全是坑（坑 3 的参数解析、白名单拒绝、未知工具名、用户没点头），而它们平时
/// 全靠云端模型触发，没法稳定复现。收 `Channel` 是因为事件必须在这一层发——
/// 只有这里知道「执行前」是什么时候。
///
/// **这个函数不会失败**：所有失败都变成回灌文本 + 一条轨迹。整轮的失败只可能来自
/// provider（网络、认证、模型不认），与工具无关。
/// 这一次调用能不能和相邻的只读调用一起跑。
///
/// 查不到工具（模型编的名字）一律按「不能并行」处理：它马上会得到一条
/// 「没有这个工具」的失败结果，没必要为它开并发。
fn parallel_safe(call: &ToolCall, env: &AgentEnv<'_>) -> bool {
    env.tools
        .find(&call.name)
        .is_some_and(|tool| tool.parallel_safe())
}

/// `execute_one` 的产出：给模型的（可能有界）、给归档的全文、是否截过、图片、轨迹。
struct ToolOutput {
    context_body: String,
    full_body: String,
    truncated: bool,
    shots: ShotImages,
    trace: ToolTrace,
}

async fn execute_one(
    call: &ToolCall,
    workspace: Option<&Workspace>,
    env: &AgentEnv<'_>,
    cancel: CancellationToken,
    tx: &Channel<StreamEvent>,
    images: &ImageBuffer,
) -> ToolOutput {
    // 参数解析失败**不是**这一层的失败（坑 3）：下面把它变成一条工具结果回灌。
    let parsed = serde_json::from_str::<Value>(&call.arguments).ok();

    // 工具查表只做一次：`source`、轨迹参数、事件参数都从这一份结果来。
    // 查不到工具（模型编的名字）时按**这一轮默认的那一层**算：深度循环记 Deep，
    // 基础联网循环记 Web。它只影响落库和封存，不影响执行。
    let tool = env.tools.find(&call.name);
    let source = tool.map(|t| t.source()).unwrap_or(env.default_source);

    // 落库的参数由工具自己决定留什么：联网工具会丢掉临时 `prompt`，其余工具原样。
    // 编出来的工具名没有实现可问，保持原文——那正是要留痕的情况。
    let trace_arguments = tool
        .map(|t| t.trace_arguments(parsed.as_ref(), &call.arguments))
        .unwrap_or_else(|| call.arguments.clone());

    // ⚠️ `ToolCall` 事件必须在**执行之前**发（坑 7）。搜索可以跑十秒，这十秒里
    // 一个 delta 都没有；不发这条，界面看起来就是卡死了。
    // 事件用同一份清洗后的参数：反解不出 `Value` 时给 `Null`（非法 JSON 原本也是
    // `Null`），界面对一份残缺的原文没有任何显示的办法。
    let event_args = serde_json::from_str::<Value>(&trace_arguments).unwrap_or(Value::Null);
    let _ = tx.send(StreamEvent::ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        args: event_args,
        source,
    });

    let media = MediaCallSink {
        id: &call.id,
        tx,
        artifact: Mutex::new(None),
    };

    let run = match &parsed {
        Some(args) => run_tool(call, args, workspace, env, cancel, images, &media).await,
        None => {
            // 原文只进日志：它可能带着模型刚生成的 prompt，不能回显到会落库的
            // 结果/summary 里。
            eprintln!(
                "[kivai] 工具参数不是合法 JSON（{}）：{}",
                call.name, call.arguments
            );
            ToolRun::not_run(ToolFailure::failed(
                "工具参数不是合法 JSON，这次调用没有执行。\
                 请重新发一次，参数要是一个完整的 JSON 对象。",
            ))
        }
    };

    // 只有工具真正跑的那一段；等用户确认的时间不算（见 `ToolRun`）。
    let duration_ms = run.exec_ms;
    let result = run.outcome;
    // 事件和轨迹各要一份；攒的时候已经封过顶，克隆一次不会失控。
    let diff = run.diff;
    // 这次调用登记过产出时才有：界面据此在工具行放定位图标。
    let output_path = run.output_path;

    // 产物只在这次调用里攒着；失败时工具不应该登记产物，真登记了也只在成功分支
    // 才会被交出去（见下面的 `Ok` 分支）。
    let artifact = media
        .artifact
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());

    let (context_body, full_body, truncated, shots, outcome, summary) = match result {
        Ok((text, shots)) => {
            let summary = brief(&text);
            let (display_output, display_truncated) = crate::domain::cap_tool_output(&text);
            let _ = tx.send(StreamEvent::ToolResult {
                id: call.id.clone(),
                ok: true,
                summary: summary.clone(),
                duration_ms,
                artifact: artifact.clone(),
                output_path: output_path.clone(),
                diff: diff.clone(),
                output: Some(display_output),
                output_truncated: display_truncated,
            });
            // 生成层就限住回灌量：最新一轮也和有界，原文另存 live/DB 归档。
            let (capped, truncated) = crate::tool_replay::cap_for_context(&call.name, &text);
            (
                tool_result(&call.name, &capped),
                text,
                truncated,
                shots,
                ToolOutcome::Ok,
                summary,
            )
        }
        Err(ToolFailure::Denied(reason)) => {
            // 拒绝单独一个事件：界面上这要显示成「我没动它」，和「执行了但失败」
            // 是两件事（`ToolFailure` 上的说明）。
            // 每次调用都会发，所以循环里的工具被拒时用户看得见，不会以为它卡住了。
            let _ = tx.send(StreamEvent::ToolDenied {
                id: call.id.clone(),
                name: call.name.clone(),
                reason: reason.clone(),
            });
            let summary = brief(&reason);
            let body = tool_denied(&call.name, &reason);
            (
                body.clone(),
                body,
                false,
                ShotImages::default(),
                ToolOutcome::Denied,
                summary,
            )
        }
        Err(ToolFailure::Failed(message)) => {
            let summary = brief(&message);
            // 失败也要限长：超长堆栈/编译错误同样能把窗口撑爆。归档仍存全文。
            let (capped, truncated) =
                crate::tool_replay::cap_for_context(&call.name, &message);
            let body = tool_error(&call.name, &capped);
            let full = tool_error(&call.name, &message);
            let (display_output, display_truncated) = crate::domain::cap_tool_output(&full);
            let _ = tx.send(StreamEvent::ToolResult {
                id: call.id.clone(),
                ok: false,
                summary: summary.clone(),
                duration_ms,
                artifact: None,
                output_path: None,
                // 改动可能已经落了一部分，那一部分正是用户最需要看到的。
                diff: diff.clone(),
                output: Some(display_output),
                output_truncated: display_truncated,
            });
            (
                body,
                full,
                truncated,
                ShotImages::default(),
                ToolOutcome::Failed,
                summary,
            )
        }
    };

    ToolOutput {
        context_body,
        full_body,
        truncated,
        shots,
        trace: ToolTrace {
            id: call.id.clone(),
            // 工具决定的留痕形状（默认原样，非法 JSON 也留）。
            arguments: trace_arguments,
            name: call.name.clone(),
            outcome,
            summary,
            duration_ms,
            source,
            artifact,
            output_path,
            diff,
        },
    }
}

/// 查表 → 有没有工作目录 → 关卡 → 执行。**这里是四个坑的交汇点**，所以顺序很讲究：
///
/// 1. **查表**：先有工具对象才能问它 `needs_confirmation()`。查不到就回一句
///    「没有这个工具」——模型编工具名是常见错误，不该终结整轮。
///    查的是**这一轮的 [`ToolSet`]**，所以 MCP 工具和本地工具走同一条路。
/// 2. **本地工具要有工作目录**：没有就拒。MCP 工具不归工作目录管，照常执行。
///    带本地工具的请求本来就不会在没有工作目录时发出去，所以这属于「理论上到不了」
///    的分支；真到了也不能 panic（`panic = "abort"`），按「拒绝」处理并说明原因。
///    判据是工具自己说的（`Tool::is_local`），不是名字前缀——名字是给人看的，
///    拿它当门禁迟早会出岔子。附件读取（`kivai_read_file` 的瘦版本）读的是库里
///    的附件正文、不碰磁盘，所以把自己标成 `is_local() == false`，不受这一条管。
/// 3. **关卡**在 `run` **之前**：`confirm` 的拒绝意味着「压根没执行过」，这个区别
///    一路上带到界面上的 `ToolDenied`。
/// 4. **执行**。
///
/// ## 2 必须在 3 之前（写工具来了之后才排得这么死）
///
/// 关卡的形状是「让工具说清自己要干什么（[`Tool::ask`]）→ 摆给用户看 → 等那一下」，
/// 而 `ask()` 收的是 [`ToolCtx`]：写工具的预览得是**绝对路径**、得知道目标存不存在
/// ——那两件事都要先有工作目录。所以顺序只能是「先确定工作目录能用，再去问用户」。
/// 反过来的话，弹框会在一个「这一轮根本没有工作目录」的情况下被摆出来，用户点允许
/// 之后才发现写不成——那是最坏的一种确认框。
///
/// 返回值里的 `exec_ms` **只算工具自己干活的那一段**，不含等用户点确认的时间
/// （见 [`ToolRun`]）。
async fn run_tool(
    call: &ToolCall,
    args: &Value,
    workspace: Option<&Workspace>,
    env: &AgentEnv<'_>,
    cancel: CancellationToken,
    images: &ImageBuffer,
    media: &dyn MediaSink,
) -> ToolRun {
    let tool = match env.tools.find(&call.name) {
        Some(tool) => tool,
        None => {
            return ToolRun::not_run(ToolFailure::failed(format!(
                "没有叫「{}」的工具。现在能用的只有：{}。",
                call.name,
                env.tools.names().join("、")
            )));
        }
    };

    // 按需加载：「没装进请求」只说明这一轮的声明里没带它，不代表模型不能用。
    // 直接调用时把它所在的组自动装上，再照常走后面的权限档/工作目录/确认/执行。
    // 装不上才是真失败（组已经不 eligible、或者到了组数上限）——把原因原样交给
    // 模型，不再让它先白挨一次「还没加载」再重来。
    if !env.tools.is_active(&call.name) {
        let group = tool.group().map(str::to_string);
        let activated = match (group, env.tools.catalog()) {
            (Some(group), Some(catalog)) => catalog.activate(&[group]).map(|_| ()),
            _ => Err(format!("「{}」这个工具现在不能调用。", call.name)),
        };
        if let Err(reason) = activated {
            return ToolRun::not_run(ToolFailure::failed(reason));
        }
    }

    // 权限档：**真正执行的那一刻**必须再问一遍「这一档准不准用这个工具」。
    //
    // 本机工具和 MCP 工具在 `ToolSet::find` 里已经按同一个判据过滤过；扩展动作
    // **故意不过滤**（声明随时可读，2026-11-05），所以这里查得到、但可能不够档，
    // 下面这句就是扩展动作在仅可查看下写文件的正常拒绝路径。判据只有
    // `Tool::required_mode` 一处，执行点不能只靠「上游过滤过」这句承诺。
    // 模型凭记忆调一个不存在的工具时，`find` 会先返回 `None`，它拿到的是
    // 「没有叫这个名字的工具，现在能用的只有…」；真查到了却不够档，才是下面这句。
    if !env.mode.allows(tool.required_mode()) {
        return ToolRun::not_run(ToolFailure::denied(format!(
            "当前权限是「{}」，这个工具需要「{}」或更高权限。告诉用户切换权限后再试。",
            env.mode.label(),
            tool.required_mode().label()
        )));
    }

    if tool.is_local() && workspace.is_none() {
        return ToolRun::not_run(ToolFailure::denied(
            "这次对话没有工作目录，所以本机的工具一个都用不了。",
        ));
    }

    // 这一次调用里写工具攒下的 diff。**每次调用新建**：轨迹是一行一次调用，
    // 上一行的改动不该出现在这一行下面。只在执行完取走，不进请求。
    let diffs = crate::tools::diff::DiffBuffer::new();

    // 这次调用登记产出的路径捕获：照常转发到 env.outputs，只顺手记下路径，
    // 调用结束后进轨迹（界面据此在工具行放定位图标）。
    let output_sink = env
        .outputs
        .map(|inner| OutputCallSink { inner, path: Mutex::new(None) });

    // 一个 `ToolCtx` 给两处用：关卡靠它算「这次动哪个文件」，执行靠它读工作目录、
    // 取消信号和备份目录。**同一个 ctx**，所以弹框里显示的路径和执行时用的路径
    // 必然同源（备份落哪儿也一样：它只认这一个字段）。
    let ctx = ToolCtx {
        workspace,
        cancel,
        backup_dir: env.backup_dir,
        apps: env.apps,
        outputs: output_sink
            .as_ref()
            .map(|sink| sink as &dyn crate::tools::OutputSink),
        plan: env.plan,
        relay: env.relay,
        images,
        media: Some(media),
        page: env.page,
        browser: env.browser,
        mode: env.mode,
        catalog: env.tools.catalog(),
        background_tasks: env.background_tasks,
        diffs: Some(&diffs),
        read_state: env.read_state,
        attachments: env.attachments,
        ocr: env.ocr.clone(),
        audio_asr: env.audio_asr.clone(),
    };

    if let Err(e) = confirm::confirm(tool, args, &ctx, env.confirmer).await {
        return ToolRun::not_run(e);
    }

    // 用户可能是在确认框上点「允许」的同时按了停止：确认过了也不该再启动。
    // 这一步和上面的循环检查是两道闸，中间隔着的是用户点确认的时间。
    if ctx.cancel.is_cancelled() {
        return ToolRun::not_run(ToolFailure::denied("已中断。"));
    }

    // 会改文件的工具：在它动手之前把工作目录记一份，聊天里那个「回滚」才有退路。
    //
    // 放在**确认之后**：用户点了拒绝就不该在磁盘上留下任何东西，包括检查点。
    // 放在**执行之前**：这一份记的是「它动手之前」的状态——回滚到它，正好是
    // 「这次调用还没发生」。
    //
    // 失败不拦工具（`CheckpointSink` 上写着理由）；`spawn_blocking` 是因为第一份
    // 快照要把整个工作目录读一遍，不能堵住异步运行时。克隆 `Workspace` 很便宜
    // （几个路径），`Arc` 是为了把 trait 对象送进闭包。
    let mut checkpoint_warning = None;
    if tool.mutates_files() {
        if let (Some(ws), Some(sink)) = (workspace, env.checkpoints.clone()) {
            let call_id = call.id.clone();
            let tool_name = call.name.clone();
            let ws = ws.clone();
            let done = tokio::task::spawn_blocking(move || {
                sink.snapshot(&ws, &call_id, &tool_name)
            })
            .await;
            match done {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    eprintln!("[检查点] 记不下来（这次改动照常执行）：{e}");
                    checkpoint_warning =
                        Some(format!("这次改动没有留下检查点（{e}），没法整体回滚。"));
                }
                Err(e) => {
                    eprintln!("[检查点] 后台任务失败（这次改动照常执行）：{e}");
                    checkpoint_warning =
                        Some(format!("这次改动没有留下检查点（{e}），没法整体回滚。"));
                }
            }
        }
    }

    // 计时从这里才开始：上面那一步等的是**人**，不是工具。
    let started = std::time::Instant::now();
    let result = tool.run(args, &ctx).await;
    // 只有成功的调用才把登记路径挂出去：失败时不该在工具行上给定位入口。
    let output_path = match &result {
        Ok(_) => output_sink.as_ref().and_then(|sink| sink.take()),
        Err(_) => None,
    };
    // 检查点没记成时，把这句话附在工具结果后面：模型看得到，才会告诉用户这次
    // 没有回滚点；只写 stderr 用户永远看不见。
    let result = match (result, checkpoint_warning) {
        (Ok(text), Some(warning)) => {
            // 放最前面：轨迹摘要取的是第一行，这样用户不展开也能看见；
            // 模型也先读到它，更可能主动告诉用户。
            Ok(format!(
                "⚠️ {warning}要能整体回滚，请先手动备份。\n\n{text}"
            ))
        }
        (result, _) => result,
    };
    let exec_ms = started.elapsed().as_millis() as u64;
    // 只取走**这次调用**新加的图。`used` 计数留在 `images` 里，所以上限是整轮的。
    //
    // 失败时也要取走（然后丢掉）：留在缓冲里的话，它们会在**下一次**调用 `take()`
    // 时被当成那次调用的图发出去——模型看到一张「上一个工具截的、但那个工具说失败了」
    // 的图，而正文里的说明对不上。宁可这张失败调用的图不出现。
    let visible = images.take();
    let generated = images.take_generated();
    ToolRun {
        outcome: result.map(|text| (text, ShotImages { visible, generated })),
        exec_ms,
        diff: diffs.take(),
        output_path,
    }
}

/// 一次工具调用的结果，外加**工具自己干活**用了多久。
///
/// `exec_ms` **不含**等用户点确认的那一段：用户把确认框摆在屏幕上去接杯水，
/// 回来点「允许」，那几分钟不是工具在跑。会话统计里的「工具调用用时」就是把这些数
/// 加起来，算进去会让那一栏莫名其妙地比模型用时还长。同理，没执行的调用
/// （查不到工具、权限不够、用户没允许）是 0。
struct ToolRun {
    outcome: std::result::Result<(String, ShotImages), ToolFailure>,
    exec_ms: u64,
    /// 写工具攒下的 unified diff。**只给人看**（事件和轨迹），不回灌给模型。
    /// 没改文件、或者工具在 `run()` 里失败时可能是 `None`。
    diff: Option<String>,
    /// 这次调用登记到产出列表的文件/目录路径（`kivai_output` / 媒体工具成功登记时）。
    output_path: Option<String>,
}

impl ToolRun {
    /// 压根没执行：没有耗时，只有一个拒绝/失败的理由。
    fn not_run(failure: ToolFailure) -> Self {
        Self {
            outcome: Err(failure),
            exec_ms: 0,
            diff: None,
            output_path: None,
        }
    }
}

/// 轨迹里那一行摘要。
///
/// 取第一行、掐到 200 字符：轨迹是**给人扫一眼**的（「它读了哪个文件、成了没有」），
/// 不是给人读的。全文在那个 `role="tool"` 的消息里，而且一次读文件的结果可以有几万
/// 字符——把它全塞进 `messages.tools_json`，数据库会迅速胀大，界面也显示不下。
fn brief(s: &str) -> String {
    let first = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut out: String = first.chars().take(SUMMARY_CHARS).collect();
    if first.chars().count() > SUMMARY_CHARS {
        out.push('…');
    }
    out
}

const SUMMARY_CHARS: usize = 200;

/// 「它把工具调用写成了正文」那句提示里贴的原文，掐到多少字符。
///
/// 比 [`SUMMARY_CHARS`] 短：这一段是**台词**（出现在聊天里的一行错误说明），
/// 不是给人读的证据全文。够看出「它吐的是模板」就行。
const EXCERPT_CHARS: usize = 160;

/// 把一段文本压成一行：给那句提示取证用。
///
/// 和 [`brief`] 的区别是**不取第一行**——这种模板常常以 `<tool_call>` 单独占一行开头，
/// 取第一行只会拿到一个没头没尾的标签，等于没给证据。
fn flat_excerpt(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(EXCERPT_CHARS).collect();
    if flat.chars().count() > EXCERPT_CHARS {
        out.push('…');
    }
    out
}

/// 循环跑到一半时攒起来的东西。
///
/// 单独一个结构体而不在 `run_inner` 里开一堆局部变量，是因为**失败路径也要拿到它**
/// ——`run_inner` 冒错时，`&mut Acc` 里的东西必须还在（见模块文档）。
#[derive(Default)]
struct Acc {
    texts: Vec<String>,
    thinks: Vec<String>,
    /// 每一轮按真实顺序排好的内容块。界面只认这一份。
    round_segments: Vec<Vec<MessageSegment>>,
    /// 下一次 provider 响应从这里接着编号，避免多轮之间块号相撞。
    next_block: usize,
    /// 最后一次请求的停止原因。
    finish: FinishReason,
    /// 失败的那次流已经交过段落，`push_partial` 不必再补一条正文块。
    partial_segments: bool,
    stats: Option<GenStats>,
    /// 缓存统计的「上一请求」和活动标记。增量写进每个请求自己的 `stats`。
    cache: CacheScan,
    traces: Vec<ToolTrace>,
    images: Vec<CapturedImage>,
    text_tool_call: Option<TextToolCall>,
    text_tool_result: Option<FakeToolResult>,
    error: Option<String>,
    error_kind: FailureKind,
    /// 本轮提前生成的 `tool_turns` 行 id，见 [`AgentOutcome::tool_turn_row_id`]。
    tool_turn_row_id: String,
    /// 这一轮实际发起的模型请求数，见 [`AgentOutcome::rounds`]。
    rounds: usize,
    /// 本轮内 assistant 消息的序号，用于生成跨消息唯一的 wire 调用 id。
    wire_round_seq: usize,
    /// 工具链表头是否成功打开；打开失败时不落盘。
    store_enabled: bool,
    /// 已成功落库的轮次数，也是下一轮的序号。
    stored_round_seq: usize,
}

impl Acc {
    /// 收一轮的产出，回「这一轮的**正文**收了没有」。
    ///
    /// 返回值不是装饰：`run_inner` 要靠它决定「模板调用那一轮要不要 pop」。
    /// 正文可能是空的（模型一个字不说就去调工具，或者这一轮只吐了一块模板残渣），
    /// 那时候它没进 `texts`，调用方再 pop 就会删掉上一轮的正文。
    fn push_round(
        &mut self,
        text: &str,
        thinking: &str,
        mut stats: GenStats,
        segments: Vec<MessageSegment>,
        finish: FinishReason,
    ) -> bool {
        // 空白轮次不收：中间轮次常常一个字都没有（模型直接就去调工具了），
        // 不滤掉的话最终回答里会夹着一堆空行。
        let t = text.trim();
        if !t.is_empty() {
            self.texts.push(t.to_string());
        }
        let th = thinking.trim();
        if !th.is_empty() {
            self.thinks.push(th.to_string());
        }
        self.finish = finish;
        // 按请求算的漏命中直接写进这次请求的 stats，多轮由 `merge_stats`
        // 相加；失败/取消的轮次因此只留下真正发生过的请求。
        self.cache.observe_stats(&mut stats);
        self.stats = Some(match self.stats.take() {
            Some(prev) => merge_stats(prev, stats),
            None => stats,
        });
        let cleaned = normalize_segments(segments);
        if !cleaned.is_empty() {
            self.round_segments.push(cleaned);
        }
        !t.is_empty()
    }

    /// 流中途失败时，把已经收到、还没来得及 `push_round` 的段落收进来。
    ///
    /// 失败的那次流可能已经吐了正文和工具调用，这些都是真的，不能跟着错误丢掉。
    fn push_partial_segments(&mut self, segments: Vec<MessageSegment>) {
        let cleaned = normalize_segments(segments);
        if !cleaned.is_empty() {
            self.round_segments.push(cleaned);
            self.partial_segments = true;
        }
    }

    /// 流中途失败时，把已经吐出来、还没来得及 `push_round` 的那半截正文收进来。
    ///
    /// 单独一个方法而不是复用 `push_round`：这里没有这一轮的统计（失败时拿不到
    /// `GenStats`），也不该把一次性失败当成「一轮成功」去合并用量。
    fn push_partial(&mut self, text: &str) {
        let t = text.trim();
        if !t.is_empty() {
            self.texts.push(t.to_string());
            // 流里一个字都没走到事件层时（例如握手就断了），段落里没有这段正文，
            // 补一块，否则界面按 segments 渲染会把它漏掉。已经收过段落就不补：
            // provider 边推边累积的正文和段落是同一份，补了会显示两遍。
            if !self.partial_segments {
                self.round_segments
                    .push(vec![MessageSegment::Text {
                        text: t.to_string(),
                    }]);
            }
        }
        self.partial_segments = false;
    }

    /// 撤掉刚推进去的这一轮正文（模型把工具调用当正文写出来的那一轮）。
    ///
    /// `texts` 和段落必须一起撤：只撤 `texts` 的话，界面上那串模板还在。
    fn drop_last_round_text(&mut self) {
        self.texts.pop();
        if let Some(last) = self.round_segments.last_mut() {
            last.retain(|s| !matches!(s, MessageSegment::Text { .. }));
            if last.is_empty() {
                self.round_segments.pop();
            }
        }
    }

    fn finish(self) -> AgentOutcome {
        AgentOutcome {
            // 空行分段：几轮正文之间是「想一想 → 说一句 → 再看 → 再说」的关系，
            // 直接拼成一坨会读不出层次。
            text: self.texts.join("\n\n"),
            thinking: self.thinks.join("\n\n"),
            segments: flatten_segments(self.round_segments),
            stats: self.stats,
            finish: self.finish,
            traces: self.traces,
            images: self.images,
            text_tool_call: self.text_tool_call,
            text_tool_result: self.text_tool_result,
            error: self.error,
            error_kind: self.error_kind,
            tool_turn_row_id: self.tool_turn_row_id,
            rounds: self.rounds,
        }
    }
}

/// 段落归一化：正文也过一遍模板残渣清理、去掉纯空白块。
///
/// 必须和 `push_round` 里对整段正文的处理保持一致，否则「正文撤了、段落还在」。
fn normalize_segments(segments: Vec<MessageSegment>) -> Vec<MessageSegment> {
    segments
        .into_iter()
        .filter_map(|segment| match segment {
            MessageSegment::Text { text } => {
                let cleaned = provider::strip_template_debris(&text);
                let t = cleaned.trim();
                (!t.is_empty()).then(|| MessageSegment::Text {
                    text: t.to_string(),
                })
            }
            MessageSegment::Thinking { text } => {
                let t = text.trim();
                (!t.is_empty()).then(|| MessageSegment::Thinking {
                    text: t.to_string(),
                })
            }
            MessageSegment::Tool { id } => Some(MessageSegment::Tool { id }),
        })
        .collect()
}

/// 把各轮段落接成一串。相邻两轮的正文之间补空行，和 `texts.join("\n\n")` 对齐；
/// 中间隔着工具/思考时本来就有层次，不再插。
fn flatten_segments(rounds: Vec<Vec<MessageSegment>>) -> Vec<MessageSegment> {
    let mut out: Vec<MessageSegment> = Vec::new();
    for round in rounds {
        for segment in round {
            if let MessageSegment::Text { text } = &segment
                && let Some(MessageSegment::Text { text: prev }) = out.last_mut()
            {
                prev.push_str("\n\n");
                prev.push_str(text);
                continue;
            }
            out.push(segment);
        }
    }
    out
}

/// 把两轮的统计加在一起。
///
/// **不能只留最后一轮的数字**：一轮深度对话是几次请求，用户要的是整轮的总账。
/// `prompt_tokens` 也是相加——每一次请求都把整段对话重发了一遍，那是真实消耗，
/// 而且它恰恰是这个功能最容易被忽略的成本（轮次越多，每轮越贵）。
///
/// **`context_tokens` 例外，它不相加**：它回答的是「这一轮上下文有多大」，
/// 即**最近一次请求**的输入（含本轮已追加的工具结果）。相加的话，一次多轮
/// 工具调用就能把用量顶到窗口的几倍、圆环显示 100%，下一轮又掉回三成——
/// 用户看到的正是这个假跳变（2026-11-05 修的）。取最新的非空值。
///
/// `tokens_per_sec` 要按相加后的数字**重算**，不能取最后一轮那个：最后一段通常
/// 最短，直接拿它的速率会偏高得离谱。
fn merge_stats(mut a: GenStats, b: GenStats) -> GenStats {
    a.output_tokens = add_opt(a.output_tokens, b.output_tokens);
    a.prompt_tokens = add_opt(a.prompt_tokens, b.prompt_tokens);
    // 缓存命中和推理明细跟着成本总账走：每发一次请求都是一次真实的输入/输出。
    a.cache_read_tokens = add_opt(a.cache_read_tokens, b.cache_read_tokens);
    a.cache_write_tokens = add_opt(a.cache_write_tokens, b.cache_write_tokens);
    a.reasoning_tokens = add_opt(a.reasoning_tokens, b.reasoning_tokens);
    // 缓存漏命中是请求级增量，照常相加。
    a.cache_missed_tokens = add_opt(a.cache_missed_tokens, b.cache_missed_tokens);
    a.cache_miss_count = add_opt(a.cache_miss_count, b.cache_miss_count);
    // 可复用前缀的分子分母也按请求相加，会话面板再相除。
    a.cache_base_tokens = add_opt(a.cache_base_tokens, b.cache_base_tokens);
    a.cache_hit_tokens = add_opt(a.cache_hit_tokens, b.cache_hit_tokens);
    // 回放改写标记是解释性的：任一请求带着它，整轮就带着。
    a.cache_miss_expected |= b.cache_miss_expected;
    // 上下文用量和构成看最近一次请求：`b` 是后发生的那一轮。
    a.context_tokens = b.context_tokens.or(a.context_tokens);
    a.context_breakdown = b.context_breakdown.or(a.context_breakdown);
    // TTFT 仍取第一次：工具轮次里后续请求的 TTFT 不是用户感知到的「等模型开口」。
    a.first_token_ms = a.first_token_ms.or(b.first_token_ms);
    a.duration_ms += b.duration_ms;
    a.tokens_per_sec = match (a.output_tokens, a.duration_ms) {
        (Some(t), d) if d > 0 => Some(t as f64 / (d as f64 / 1000.0)),
        _ => None,
    };
    a
}

/// 两个可能缺的数字相加：缺一个就用另一个，都缺才缺。
fn add_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (x, None) => x,
        (None, y) => y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这些测试都是本地工具那条路——MCP 工具在 `deep::mcp` 和自己的测试里。
    use crate::domain::{ImagePart, ToolCall};
    use crate::tools::confirm::{Ask, AskKind};
    use crate::tools::{Risk, Tool, ToolList};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tauri::ipc::InvokeResponseBody;

    /// 一个真 `Channel`，把发出的事件收进一个 `Arc<Mutex<Vec<>>`。
    ///
    /// 用真的而不是 mock：`Channel::new` 在 tauri 2.12 上是公开的
    /// （`tauri::ipc::Channel::new`），所以**离线也能跑通事件这条路径**——
    /// 而事件正是坑 7 的全部内容（工具执行前必须发）。不测它等于没测。
    fn collector() -> (
        Channel<StreamEvent>,
        std::sync::Arc<std::sync::Mutex<Vec<StreamEvent>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let ch = Channel::new(move |body| {
            // `body` 就是前端收到的那份 JSON，这里照着前端的方式解回来：
            // 走一遍序列化，才不会出现「Rust 侧以为的字段名」和「前端收到的」不一致
            // 这种只在真机上才暴露的错。
            if let InvokeResponseBody::Json(s) = body
                && let Ok(e) = serde_json::from_str::<StreamEvent>(&s)
            {
                sink.lock().map(|mut v| v.push(e)).ok();
            }
            Ok(())
        });
        (ch, seen)
    }

    #[test]
    fn verify_note_quotes_the_real_error_and_says_when_it_is_the_last_chance() {
        let failures = vec![VerifyFailure {
            label: "cargo check（src-tauri）".into(),
            output: "error[E0425]: cannot find value `x`\n  --> src/main.rs:3:5".into(),
        }];
        let first = verify_note_text(&failures, false);
        assert!(first.contains("cargo check（src-tauri）"), "{first}");
        assert!(first.contains("error[E0425]"), "报错要原样给它，不能转述：{first}");
        assert!(first.contains("自动再检查一遍"), "{first}");
        assert!(!first.contains("最后一次"), "{first}");

        let last = verify_note_text(&failures, true);
        assert!(last.contains("最后一次"), "{last}");
        assert!(last.contains("不要把没通过的检查说成通过"), "{last}");
    }

    #[test]
    fn a_huge_verify_output_is_clipped_but_keeps_the_tail() {
        let failures = vec![VerifyFailure {
            label: "tsc --noEmit".into(),
            output: format!("{}\n最终错误在这里", "x".repeat(20_000)),
        }];
        let note = verify_note_text(&failures, false);
        assert!(note.contains("最终错误在这里"), "该留尾巴，不是留开头");
        assert!(note.chars().count() < 20_000, "不能把整份输出塞回上下文");
    }

    #[test]
    fn inrun_guard_does_not_cap_successful_compactions() {
        let mut guard = InRunCompactionGuard::default();
        for _ in 0..5 {
            assert!(guard.allowed(None));
            guard.succeeded(false);
        }
        assert!(guard.allowed(None), "成功压缩不再有整轮次数上限");
    }

    #[test]
    fn inrun_guard_trips_after_two_consecutive_failures() {
        let mut guard = InRunCompactionGuard::default();
        guard.failed(None, FailureKind::Other);
        assert!(guard.allowed(None), "一次失败还不该熔断");
        guard.failed(None, FailureKind::Other);
        assert!(!guard.allowed(None));
    }

    #[test]
    fn inrun_guard_success_resets_the_failure_streak() {
        let mut guard = InRunCompactionGuard::default();
        guard.failed(None, FailureKind::Other);
        guard.succeeded(false);
        guard.failed(None, FailureKind::Other);
        assert!(guard.allowed(None), "成功一次后失败计数已清零");
        guard.failed(None, FailureKind::Other);
        assert!(!guard.allowed(None));
    }

    #[test]
    fn inrun_guard_over_budget_disables_even_on_success() {
        let mut guard = InRunCompactionGuard::default();
        guard.succeeded(true);
        assert!(!guard.allowed(None));
    }

    #[test]
    fn inrun_guard_over_budget_disable_is_sticky() {
        let mut guard = InRunCompactionGuard::default();
        guard.succeeded(true);
        guard.succeeded(false);
        assert!(!guard.allowed(None));
    }

    struct FakeSink {
        failures: AtomicUsize,
    }

    impl SummarySink for FakeSink {
        fn save_summary(
            &self,
            _: SummaryPersist,
        ) -> Option<crate::domain::CompactionBoundary> {
            None
        }
        fn compress_failures(&self) -> usize {
            self.failures.load(Ordering::SeqCst)
        }
        fn note_compress_failure(&self) -> usize {
            self.failures.fetch_add(1, Ordering::SeqCst) + 1
        }
    }

    #[test]
    fn inrun_guard_uses_the_shared_breaker_from_the_sink() {
        let sink = FakeSink {
            failures: AtomicUsize::new(0),
        };
        let guard = InRunCompactionGuard::default();
        assert!(guard.allowed(Some(&sink)));
        assert_eq!(sink.note_compress_failure(), 1);
        assert_eq!(sink.note_compress_failure(), 2);
        assert!(guard.allowed(Some(&sink)), "两次失败还没到状态级上限");
        assert_eq!(
            sink.note_compress_failure(),
            crate::state::MAX_AUTO_COMPRESS_FAILURES
        );
        assert!(!guard.allowed(Some(&sink)));
    }

    #[test]
    fn inrun_guard_does_not_double_count_when_a_sink_exists() {
        let sink = FakeSink {
            failures: AtomicUsize::new(0),
        };
        let mut guard = InRunCompactionGuard::default();
        guard.failed(Some(&sink), FailureKind::Other);
        guard.failed(Some(&sink), FailureKind::Other);
        assert!(guard.allowed(Some(&sink)));
        assert!(guard.allowed(None), "有落库口时不再累加本地失败计数");
    }

    #[test]
    fn external_failures_never_trip_the_local_guard() {
        let mut guard = InRunCompactionGuard::default();
        for kind in [
            FailureKind::QuotaExhausted,
            FailureKind::Auth,
            FailureKind::ModelUnavailable,
            FailureKind::RateLimited,
        ] {
            guard.failed(None, kind);
            guard.failed(None, kind);
        }
        assert!(guard.allowed(None), "额度/鉴权/模型/限流不计入本地熔断");
        guard.failed(None, FailureKind::Other);
        guard.failed(None, FailureKind::Other);
        assert!(!guard.allowed(None), "真正的压缩失败仍会熔断");
    }

    fn tool_msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: Some("t".into()),
            thinking: None,
        }
    }

    /// 合计超预算：从最旧的开始换成预览，最新那条保留全文，句柄要留在正文里。
    #[test]
    fn an_oversized_batch_masks_the_oldest_results() {
        let big = "字".repeat(2_000);
        let mut msgs = vec![
            (tool_msg(&big), "live_0_0".to_string()),
            (tool_msg(&big), "live_0_1".to_string()),
            (tool_msg(&big), "live_0_2".to_string()),
        ];
        let masked = mask_round_tool_results(&mut msgs, 2_100);
        assert_eq!(masked.len(), 2);
        assert_eq!(masked[0].archive_id, "live_0_0");
        assert_eq!(masked[0].replacement, msgs[0].0.content);
        assert!(msgs[0].0.content.chars().count() < 2_000, "最旧的先换");
        assert!(msgs[0].0.content.contains("live_0_0"), "换下来要留取回句柄");
        assert_eq!(
            msgs[2].0.content.chars().count(),
            2_000,
            "最新的保留全文，模型还要看现场"
        );
        assert!(!msgs[2].0.content.contains("kivai_tool_result"));
    }

    /// 没超预算就一个字不动；没有句柄的（子 Agent）也不动——换了就取不回来。
    #[test]
    fn within_budget_or_without_a_handle_is_left_alone() {
        let big = "字".repeat(2_000);
        let mut fits = vec![
            (tool_msg("短的"), "live_0_0".to_string()),
            (tool_msg("也短"), "live_0_1".to_string()),
        ];
        assert!(mask_round_tool_results(&mut fits, 10_000).is_empty());
        assert_eq!(fits[0].0.content, "短的");

        let mut no_handle = vec![
            (tool_msg(&big), String::new()),
            (tool_msg(&big), String::new()),
        ];
        assert!(mask_round_tool_results(&mut no_handle, 100).is_empty());
        assert_eq!(no_handle[0].0.content.chars().count(), 2_000);
    }

    fn ws() -> Workspace {
        let p = std::env::temp_dir().join("kivai-agent-test-ws");
        std::fs::create_dir_all(&p).unwrap();
        Workspace::new(&p).unwrap()
    }

    /// 一个**独享的**空工作目录。要真的落文件的测试用它：共用 `kivai-agent-test-ws`
    /// 的话，两个测试并行跑会互相看见对方写的东西。
    fn fresh_ws(tag: &str) -> (Workspace, std::path::PathBuf) {
        let p = std::env::temp_dir().join(format!(
            "kivai-agent-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        (Workspace::new(&p).unwrap(), p)
    }

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments: args.into(),
        }
    }

    /// 「等用户点头」的假确认者：按真的那条路走一遍——**发 `ToolConfirm` 事件**，
    /// 并记下「被问的时候，`ToolCall` 事件到了没有」。
    ///
    /// 事件那条路的真身在 `deep::commands::FrontendConfirmer`（它还要等一个
    /// `oneshot`、还要看取消和超时）。这里重放它的前半段，因为本模块真正拥有的是
    /// **顺序**：「先报『我要调工具了』，再去问用户」——反过来的话，界面上会先弹一个
    /// 引用不到任何工具行的确认框，用户看着它点允许，而后台那条「正在调用」才刚出现。
    struct AsksWithEvents {
        tx: Channel<StreamEvent>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<StreamEvent>>>,
        asks: AtomicUsize,
        tool_call_was_announced: AtomicUsize,
        answer: bool,
    }

    #[async_trait::async_trait]
    impl Confirmer for AsksWithEvents {
        async fn ask(
            &self,
            tool: &str,
            brief: &Ask,
            _cancel: &CancellationToken,
        ) -> std::result::Result<bool, ToolFailure> {
            self.asks.fetch_add(1, Ordering::SeqCst);
            let announced = self
                .seen
                .lock()
                .map(|v| v.iter().any(|e| matches!(e, StreamEvent::ToolCall { .. })))
                .unwrap_or(false);
            if announced {
                self.tool_call_was_announced.fetch_add(1, Ordering::SeqCst);
            }
            let _ = self.tx.send(StreamEvent::ToolConfirm {
                id: "call_1".into(),
                name: tool.into(),
                summary: brief.summary.clone(),
                preview: brief.preview.clone(),
                existing: brief.existing.clone(),
                // 和 `FrontendConfirmer::ask` 一样从 `AskKind::wire()` 取——这个假的
                // 确认者发出去的事件形状要和真的一样，不然形状测试挡不住的事会漏到真机上。
                kind: brief.kind.wire().to_string(),
                can_grant: brief.grant.is_some(),
                grant_label: brief.grant.as_ref().map(|g| g.label.to_string()),
                can_remember: brief.persist.is_some(),
            });
            Ok(self.answer)
        }
    }

    /// 一直等到有人喊停的确认者（用户按了 Esc / 新一轮开始）。
    ///
    /// 它测的是**取消令牌一路传到了确认这一步**：`run_tool` 要是自己另建一个
    /// `CancellationToken`，这里的 `cancelled()` 永远不会醒，测试会卡住——而真机上
    /// 的症状是「按 Esc 之后界面停止转了，AI 却一直不往下走」。
    struct WaitsForCancel;

    #[async_trait::async_trait]
    impl Confirmer for WaitsForCancel {
        async fn ask(
            &self,
            _tool: &str,
            _brief: &Ask,
            cancel: &CancellationToken,
        ) -> std::result::Result<bool, ToolFailure> {
            cancel.cancelled().await;
            Err(ToolFailure::denied("用户中断了这一轮，所以什么都没写。"))
        }
    }

    /// 参数不是合法 JSON：要变成一条**结果**，不是失败（坑 3）。
    ///
    /// 这条锁的是「小模型吐坏参数时功能还能继续」。写成 `return Err` 的话，
    /// 用户看到的是「读文件失败」加上前功尽弃，而实际上模型下一轮自己就能改好。
    #[tokio::test]
    async fn bad_json_arguments_become_a_result_not_an_error() {
        let (tx, seen) = collector();
        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call("kivai_list_dir", "{\"path\": \"E:\\\", }"),
            Some(&ws()),
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Failed);
        assert!(body.contains("参数不是合法 JSON"), "实际：{body}");
        assert!(body.contains(r#"status="failed""#));
        // 回灌给模型的正文和 summary 都**不能**带原文：参数里可能有模型刚生成的
        // prompt，会跟着消息落进 `tools_json`。原文只进本地日志。
        assert!(!body.contains(r#"E:\"#), "不该回显原文：{body}");
        assert!(!trace.summary.contains(r#"E:\"#), "summary 不该带原文：{}", trace.summary);
        // 非 Web 工具的轨迹仍留原样文本（哪怕它不合法）——这条没变。
        assert_eq!(trace.arguments, "{\"path\": \"E:\\\", }");

        // 失败也要发结果事件：不发的话界面上那条「正在调用…」会永远停在那儿
        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolResult { ok: false, .. })),
            "失败要发 ok=false 的结果事件：{events:?}"
        );
    }

    /// 模型编了一个不存在的工具名：要回灌一份可用的名单，而不是终结整轮。
    ///
    /// 这里用的名字必须**真的**不存在。曾经用的是 `kivai_write_file`——那时候它是
    /// 「编出来的名字」的样本，等写工具真做出来了，这条测试就成了「拿一个真工具当
    /// 假名」，红是应该的（它就是这么被发现的）。`kivai_delete_file` 是模型很容易
    /// 编出来的一个（它确实很想要这个能力），而本版**故意**没有。
    #[tokio::test]
    async fn unknown_tool_lists_the_real_ones() {
        let (tx, _seen) = collector();
        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call("kivai_delete_file", "{}"),
            Some(&ws()),
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Failed);
        assert!(body.contains("kivai_read_file"), "要告诉它有哪些工具：{body}");
        assert!(body.contains("kivai_list_dir"));
        // 名单里必须带上写工具——漏了的话模型以为自己不能写文件，
        // 于是接着去编 `kivai_delete_file` 这种名字。
        assert!(body.contains("kivai_write_file"), "{body}");
    }

    /// 白名单之外：是 `Denied`，而且要发 `ToolDenied` 事件。
    ///
    /// `Denied` 和 `Failed` 混起来的话，界面上「我没动它」和「我做了但没成」就分不开了
    /// ——用户据此判断要不要放宽工作目录，混了就判断不了。
    #[tokio::test]
    async fn outside_the_workspace_is_denied_with_its_own_event() {
        let (tx, seen) = collector();
        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call("kivai_list_dir", r#"{"path":"C:\\Windows"}"#),
            Some(&ws()),
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Denied);
        assert!(body.contains(r#"status="denied""#), "实际：{body}");

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        assert!(
            events.iter().any(|e| matches!(e, StreamEvent::ToolDenied { .. })),
            "拒绝必须单独发事件：{events:?}"
        );
    }

    /// **坑 7**：`ToolCall` 事件必须在执行**之前**发。
    ///
    /// 这条没法直接断言时序，但可以断言「它发了，而且带上了工具名」——而函数体里的
    /// 顺序（`tx.send` 在 `run_tool(...).await` 之前）是靠代码结构保证的。
    /// 顺序写反的症状是「搜索跑十秒，界面十秒没有任何变化」，跑一次真机就看得见，
    /// 但那要跑到真机才知道；这里至少把「事件发了」钉住。
    #[tokio::test]
    async fn every_call_announces_itself_before_running() {
        let (tx, seen) = collector();
        let ToolOutput { trace, .. } = execute_one(
            &call("kivai_list_dir", "{}"),
            Some(&ws()),
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;
        assert_eq!(trace.outcome, ToolOutcome::Ok);

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let first = events.first().expect("至少要有一个事件");
        assert!(
            matches!(first, StreamEvent::ToolCall { name, .. } if name == "kivai_list_dir"),
            "第一个事件必须是 ToolCall：{events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, StreamEvent::ToolResult { ok: true, .. })),
            "成功要有 ToolResult：{events:?}"
        );
    }

    /// 非法 JSON 时事件里给 `Null`，但轨迹里留原文——两者用途不同，不能混。
    #[tokio::test]
    async fn the_event_carries_null_args_but_the_trace_keeps_the_text() {
        let (tx, seen) = collector();
        let ToolOutput { trace, .. } = execute_one(
            &call("kivai_list_dir", "这不是 JSON"),
            Some(&ws()),
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        assert!(
            matches!(events.first(), Some(StreamEvent::ToolCall { args, .. }) if args.is_null()),
            "事件里给 Null：{events:?}"
        );
        assert_eq!(trace.arguments, "这不是 JSON", "轨迹里必须是原样文本");
    }

    /// `kivai_web_fetch` 的 `prompt` 不进轨迹，也不进事件参数。
    ///
    /// prompt 是模型临时生成的检索意图，只服务于这一次抓取；跟着 `tools_json`
    /// 长期留库就是用户说的「中间数据冗余」。
    #[tokio::test]
    async fn web_fetch_trace_drops_the_prompt() {
        struct NoWeb;

        #[async_trait::async_trait]
        impl crate::web::tools::WebAccess for NoWeb {
            async fn search(
                &self,
                _query: &str,
            ) -> crate::error::Result<Vec<crate::web::search::Hit>> {
                Ok(Vec::new())
            }

            async fn fetch(
                &self,
                _url: &str,
            ) -> crate::error::Result<crate::web::fetch::Page> {
                Ok(crate::web::fetch::Page {
                    url: "https://example.com".into(),
                    title: "示例页".into(),
                    text: "正文".into(),
                })
            }

            async fn distill(
                &self,
                _page: &crate::web::fetch::Page,
                _prompt: &str,
            ) -> crate::error::Result<String> {
                Ok("这里是提炼结果。".into())
            }
        }

        let tool: Arc<dyn Tool> = Arc::new(crate::web::tools::WebFetch::new(Arc::new(NoWeb)));
        let toolset = ToolList::new(vec![tool]);
        let deny = AlwaysDeny;
        let env = AgentEnv {
            confirmer: &deny,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &toolset,
            default_source: ToolSource::Web,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };

        let (tx, seen) = collector();
        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call(
                crate::web::tools::FETCH_TOOL,
                r#"{"url":"https://example.com","prompt":"找出价格"}"#,
            ),
            None,
            &env,
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.arguments, r#"{"url":"https://example.com"}"#);
        assert!(!trace.arguments.contains("找出价格"));
        assert!(!trace.summary.contains("找出价格"));
        assert!(!body.contains("找出价格"));
        // 输出第一行是元数据，所以 summary（`brief` 取前几十字）不会带提炼结果。
        assert!(
            body.contains("网页：示例页\n网址：https://example.com"),
            "{body}"
        );
        assert_eq!(trace.summary, "网页：示例页");

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        match events.first() {
            Some(StreamEvent::ToolCall { args, .. }) => {
                assert_eq!(args["url"], "https://example.com");
                assert!(args.get("prompt").is_none(), "事件里也不该有 prompt：{args}");
            }
            other => panic!("第一个事件必须是 ToolCall：{other:?}"),
        }
    }

    /// 一个假的 MCP 工具：不是本机工具（`is_local = false`）。它没给
    /// `grant` / `persist`（见 `ask_brief`），所以这个假工具每次都要确认。
    struct FakeMcp;

    #[async_trait::async_trait]
    impl Tool for FakeMcp {
        fn name(&self) -> &str {
            "mcp__demo__echo"
        }
        fn description(&self) -> &str {
            "假的 MCP 工具，只给门禁测试用，说明写够长就行。"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn is_local(&self) -> bool {
            false
        }
        fn needs_confirmation(&self) -> bool {
            true
        }
        fn risk(&self) -> crate::tools::Risk {
            crate::tools::Risk::Execute
        }
        fn ask(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> std::result::Result<Ask, ToolFailure> {
            Ok(Ask {
                summary: "想用 MCP 服务器「demo」的工具「echo」。".into(),
                preview: "{}".into(),
                existing: None,
                kind: AskKind::Mcp,
                grant: None,
                persist: Some("mcp__demo__echo".into()),
                scope: Some(crate::tools::confirm::AutoScope::McpCall),
            })
        }
        async fn run(
            &self,
            _args: &Value,
            _ctx: &ToolCtx<'_>,
        ) -> std::result::Result<String, ToolFailure> {
            Ok("echo".into())
        }
    }

    /// **用户定的层级**：MCP 和工作目录并列。没有工作目录时本地工具全没有，
    /// MCP 工具照样能跑，而且这个假工具（`grant: None`）**每一次都问**。
    #[tokio::test]
    async fn mcp_tools_run_without_a_workspace_and_always_ask() {
        let (tx, seen) = collector();
        let asker = AsksWithEvents {
            tx: tx.clone(),
            seen: seen.clone(),
            asks: AtomicUsize::new(0),
            tool_call_was_announced: AtomicUsize::new(0),
            answer: true,
        };
        let set = ToolList::new(vec![Arc::new(FakeMcp)]);
        let env = AgentEnv {
            confirmer: &asker,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &set,
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };

        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call("mcp__demo__echo", "{}"),
            // 没有工作目录——本地工具在这种情况下会被拒，MCP 不该被拒
            None,
            &env,
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Ok, "{trace:?}");
        assert!(body.contains("echo"), "{body}");
        assert_eq!(asker.asks.load(Ordering::SeqCst), 1, "MCP 工具每一次都要问");

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let confirm = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolConfirm {
                    kind, can_grant, ..
                } => Some((kind.clone(), *can_grant)),
                _ => None,
            })
            .expect("没有弹确认");
        assert_eq!(confirm.0, "mcp", "线上名字要和 `AskKind::Mcp::wire()` 一致");
        assert!(!confirm.1, "MCP 工具不许有「本轮都允许」");
    }

    /// 等用户点确认的那一段**不是**工具在跑。
    ///
    /// 会话统计里的「工具调用用时」= 这些 `durationMs` 之和。把等确认算进去的话，
    /// 用户把框摆在屏幕上去了趟厨房，回来点「允许」，那一栏就会凭空多出几分钟——
    /// 同一个数还会写进轨迹，重开界面后照样在。
    #[tokio::test]
    async fn waiting_for_the_user_is_not_tool_time() {
        struct SlowAllow;

        #[async_trait::async_trait]
        impl Confirmer for SlowAllow {
            async fn ask(
                &self,
                _tool: &str,
                _brief: &Ask,
                _cancel: &CancellationToken,
            ) -> std::result::Result<bool, ToolFailure> {
                std::thread::sleep(std::time::Duration::from_millis(80));
                Ok(true)
            }
        }

        let (_tx, _seen) = collector();
        let set = ToolList::new(vec![Arc::new(FakeMcp)]);
        let env = AgentEnv {
            confirmer: &SlowAllow,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &set,
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };

        let wall = std::time::Instant::now();
        let run = run_tool(
            &call("mcp__demo__echo", "{}"),
            &serde_json::json!({}),
            None,
            &env,
            CancellationToken::new(),
            &ImageBuffer::default(),
            &crate::tools::NO_MEDIA,
        )
        .await;
        let wall_ms = wall.elapsed().as_millis() as u64;

        assert!(run.outcome.is_ok(), "这条测试走的是「允许」那条路");
        assert!(
            wall_ms > run.exec_ms + 40,
            "等确认那段应当远大于工具用时：exec {}ms / 墙钟 {wall_ms}ms",
            run.exec_ms
        );
    }

    /// 用户点「允许」的同时按了停止：确认虽然过了，工具也不能启动。
    ///
    /// 这条和循环里的派发前检查是两道闸，中间隔着的是用户点确认的时间。
    #[tokio::test]
    async fn a_cancelled_turn_does_not_start_a_tool_after_confirmation() {
        struct Allows;

        #[async_trait::async_trait]
        impl Confirmer for Allows {
            async fn ask(
                &self,
                _tool: &str,
                _brief: &Ask,
                _cancel: &CancellationToken,
            ) -> std::result::Result<bool, ToolFailure> {
                Ok(true)
            }
        }

        let set = ToolList::new(vec![Arc::new(FakeMcp)]);
        let env = AgentEnv {
            confirmer: &Allows,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &set,
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };
        let cancel = CancellationToken::new();
        cancel.cancel();

        let run = run_tool(
            &call("mcp__demo__echo", "{}"),
            &serde_json::json!({}),
            None,
            &env,
            cancel,
            &ImageBuffer::default(),
            &crate::tools::NO_MEDIA,
        )
        .await;

        assert!(run.outcome.is_err(), "取消了就不该执行");
        assert_eq!(run.exec_ms, 0, "没执行的调用不该有工具用时");
    }

    /// 没有工作目录时工具一律拒绝，**不能 panic**（release 下 `panic = "abort"` 会杀进程）。
    #[tokio::test]
    async fn no_workspace_denies_instead_of_panicking() {
        let (tx, _seen) = collector();
        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call("kivai_list_dir", "{}"),
            None,
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;
        assert_eq!(trace.outcome, ToolOutcome::Denied);
        assert!(body.contains("没有工作目录"));
    }

    /// 用户没允许的写：**磁盘上一个字节都没多**，回灌的是 `denied`，轨迹里留一条
    /// 「它想写但没写」。
    ///
    /// 这条从注册表一路走到 `fs_write`，中间过 `run_tool` 的关卡。它测的是「整条路上
    /// 那道闸门没被绕过」——只有 `fs_write` 自己的测试是不够的：那儿的调用方是
    /// `policy::confirm`，而真机上真正决定顺序的是本模块的 `run_tool`。
    #[tokio::test]
    async fn a_write_the_user_did_not_allow_never_touches_the_disk() {
        let (ws, dir) = fresh_ws("denied");
        let (tx, seen) = collector();
        // 先放一个已有文件：新建不弹框（直接写），覆盖才走确认这条路。这条测试要测
        // 的是「用户拒绝了，一个字节都别动」，所以目标得是那个会问的。
        let target = dir.join("报告.md");
        std::fs::write(&target, "旧内容\n").unwrap();
        let args = r##"{"path":"报告.md","content":"# 报告\n"}"##;

        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call("kivai_write_file", args),
            Some(&ws),
            &AgentEnv::deny_all(),
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Denied, "轨迹：{trace:?}");
        assert!(body.contains(r#"status="denied""#), "实际：{body}");
        assert!(body.contains("没有允许"), "回灌的话要说清是「没允许」：{body}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "旧内容\n",
            "拒绝了却动了文件"
        );

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolDenied { .. })),
            "拒绝要单独发事件：{events:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 用户允许的写：文件真的落下去，而且事件顺序是
    /// `ToolCall → ToolConfirm → ToolResult`。
    ///
    /// 顺序是这条测试的全部意义：`ToolCall` 先发（界面先有那条「正在调用…」），
    /// 确认框跟在它后面（框里引用得到那一行），结果最后。**反过来的话**，用户会在
    /// 一个引用不到任何东西的框上点允许——而且事后回看轨迹，那一步执行起来
    /// 完全没有前因。
    #[tokio::test]
    async fn an_allowed_write_lands_and_the_events_are_in_order() {
        let (ws, dir) = fresh_ws("allowed");
        let (tx, seen) = collector();
        // 先放一个已有文件：新建不弹框，覆盖才会经过 `ToolConfirm`，而这条测试
        // 要测的正是「框和事件谁先谁后」。
        let target = dir.join("报告.md");
        std::fs::write(&target, "旧内容\n").unwrap();
        let asker = AsksWithEvents {
            tx: tx.clone(),
            seen: seen.clone(),
            asks: AtomicUsize::new(0),
            tool_call_was_announced: AtomicUsize::new(0),
            answer: true,
        };
        // 备份目录落在这条测试自己的临时目录里（末尾 `remove_dir_all(dir)` 会连它
        // 一起收走）。**放在工作目录内只是测试的方便**——真实的应用把它放在数据目录
        // 下面，理由见 `ToolCtx::backup_dir`。这里写的是覆盖，所以备份真的会发生；
        // 它能不能落下去也顺便被这条测试盯着。
        let backups = dir.join("backups");
        let env = AgentEnv {
            confirmer: &asker,
            backup_dir: &backups,
            // 这条测试只关心备份落在哪儿；检查点由 `deep::checkpoints` 自己的
            // 测试覆盖。
            checkpoints: None,
            background_tasks: None,
            verify: None,
            // 这条测试里没有启动应用的事；空名单 = 一个也启动不了（fail-closed）。
            apps: &[],
            tools: local_tools(),
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };
        let body = "# 报告\n\n- 一件\n";
        let args = format!(
            r#"{{"path":"报告.md","content":{}}}"#,
            serde_json::to_string(body).unwrap()
        );

        let ToolOutput { context_body: out, trace, .. } = execute_one(
            &call("kivai_write_file", &args),
            Some(&ws),
            &env,
            CancellationToken::new(),
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Ok, "{trace:?}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            body,
            "允许了却没写对内容"
        );
        assert!(out.contains("报告.md"), "{out}");

        let events = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let shape: Vec<&str> = events
            .iter()
            .map(|e| match e {
                StreamEvent::ToolCall { .. } => "ToolCall",
                StreamEvent::ToolConfirm { .. } => "ToolConfirm",
                StreamEvent::ToolResult { .. } => "ToolResult",
                StreamEvent::ToolDenied { .. } => "ToolDenied",
                other => panic!("这一步不该有别的事件：{other:?}"),
            })
            .collect();
        assert_eq!(shape, vec!["ToolCall", "ToolConfirm", "ToolResult"], "{events:?}");

        // 顺序也**确实**是那个顺序：问用户的时候，ToolCall 早就发出去了。
        assert_eq!(asker.asks.load(Ordering::SeqCst), 1, "该问用户的时候没问");
        assert_eq!(
            asker.tool_call_was_announced.load(Ordering::SeqCst),
            1,
            "问用户的时候 ToolCall 还没发出去——界面上会先弹一个引用不到工具行的框"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 等用户点头的时候来了取消（Esc / 新一轮）→ **`Denied`，不是 `Failed`**，
    /// 而且文件不存在。
    ///
    /// 取消令牌是**这一轮那一个**：`run_tool` 自己另建一个 token 的话，这里会一直
    /// 等到超时（测试会卡住），真机上的症状是「Esc 之后停止按钮不转了，AI 也不动」。
    #[tokio::test]
    async fn cancelling_while_waiting_for_the_user_denies_without_writing() {
        let (ws, dir) = fresh_ws("cancel");
        // 先放一个已有文件：新建不弹框（一取消就晚了），覆盖才会停在确认那一步。
        let target = dir.join("报告.md");
        std::fs::write(&target, "旧内容\n").unwrap();
        let (tx, _seen) = collector();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            c.cancel();
        });

        let ToolOutput { context_body: body, trace, .. } = execute_one(
            &call(
                "kivai_write_file",
                r##"{"path":"报告.md","content":"# 报告\n"}"##,
            ),
            Some(&ws),
            &AgentEnv {
                confirmer: &WaitsForCancel,
                backup_dir: Path::new(""),
                checkpoints: None,
                background_tasks: None,
                verify: None,
                apps: &[],
                tools: local_tools(),
                default_source: ToolSource::Deep,
                outputs: None,
                plan: None,
                relay: None,
                page: None,
                browser: None,
                mode: PermissionMode::Default,
                turn_sink: None,
                summary_sink: None,
                read_state: None,
                attachments: None,
                ocr: None,
                audio_asr: None,
            }
            ,
            cancel,
            &tx,
            &ImageBuffer::default(),
        )
        .await;

        assert_eq!(trace.outcome, ToolOutcome::Denied, "中断不是「失败」：{trace:?}");
        assert!(body.contains(r#"status="denied""#), "{body}");
        assert!(body.contains("中断"), "{body}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "旧内容\n",
            "中断了却动了文件"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 摘要取第一行、掐长度。轨迹是给人扫一眼的，不是给人读的。
    #[test]
    fn brief_keeps_one_short_line() {
        assert_eq!(brief("\n\n  第一行  \n第二行"), "第一行");
        assert_eq!(brief(""), "");
        assert_eq!(brief("   \n  \n"), "");

        let long = "啊".repeat(500);
        let b = brief(&long);
        assert_eq!(b.chars().count(), SUMMARY_CHARS + 1, "掐到上限再加一个省略号");
        assert!(b.ends_with('…'));
    }

    /// 多轮统计要相加并**重算**速率。
    ///
    /// 只留最后一轮的话，用户看到的 tok/s 会偏高得离谱——而状态栏那个数字是用户
    /// 判断「这个功能值不值」的依据之一。
    #[test]
    fn stats_add_up_across_rounds() {
        let a = GenStats {
            output_tokens: Some(100),
            prompt_tokens: Some(1000),
            context_tokens: Some(1000),
            context_breakdown: None,
            first_token_ms: None,
            duration_ms: 2000,
            tokens_per_sec: Some(50.0),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            ..Default::default()
        };
        let b = GenStats {
            output_tokens: Some(50),
            prompt_tokens: Some(3000),
            context_tokens: Some(3000),
            context_breakdown: None,
            first_token_ms: None,
            duration_ms: 2000,
            tokens_per_sec: Some(25.0),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            ..Default::default()
        };
        let m = merge_stats(a, b);

        assert_eq!(m.output_tokens, Some(150));
        assert_eq!(m.prompt_tokens, Some(4000), "每轮都重发了整段对话，是真实成本");
        assert_eq!(
            m.context_tokens,
            Some(3000),
            "上下文占用取最近一次请求（含本轮工具结果），但不跨轮相加"
        );
        assert_eq!(m.duration_ms, 4000);
        // 150 token / 4 秒 = 37.5，既不是 50 也不是 25
        assert_eq!(m.tokens_per_sec, Some(37.5));
    }

    /// 构成和 `context_tokens` 同一条口径：取最近一次请求。
    #[test]
    fn breakdown_comes_from_the_latest_request() {
        let first = ContextBreakdown {
            system_tokens: 10,
            tools_tokens: 20,
            replay_tokens: 30,
            replay_args_tokens: None,
            summary_tokens: 5,
        };
        let later = ContextBreakdown {
            system_tokens: 99,
            tools_tokens: 99,
            replay_tokens: 0,
            replay_args_tokens: Some(0),
            summary_tokens: 0,
        };
        let a = GenStats {
            context_breakdown: Some(first),
            ..Default::default()
        };
        let b = GenStats {
            context_breakdown: Some(later.clone()),
            ..Default::default()
        };
        assert_eq!(merge_stats(a, b).context_breakdown, Some(later));
    }

    /// 系统提示词、工具及子Agent、工具结果回放各进各的桶。
    #[test]
    fn breakdown_splits_system_tools_and_replay() {
        let specs = vec![ToolSpec {
            name: "kivai_list_dir".into(),
            description: "列目录".into(),
            parameters: serde_json::json!({ "type": "object" }),
        }];
        let replay = ToolCall {
            id: "replay_row_0_0".into(),
            name: "kivai_list_dir".into(),
            arguments: "{}".into(),
        };
        let messages = vec![
            ChatMessage::system("系统".repeat(50)),
            ChatMessage::user("看一下"),
            ChatMessage {
                role: "assistant".into(),
                content: String::new(),
                images: Vec::new(),
                tool_calls: Some(vec![replay.clone()]),
                tool_call_id: None,
                thinking: None,
            },
            ChatMessage {
                role: "tool".into(),
                content: "文件 A".into(),
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: Some(replay.id.clone()),
                thinking: None,
            },
            ChatMessage {
                role: "tool".into(),
                content: "本轮的结果".into(),
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                thinking: None,
            },
        ];

        let bd = context_breakdown(&messages, Some(&specs), 7, 11);

        // system 总量 101，扣掉摘要 7 和名单 11。
        assert_eq!(
            bd.system_tokens,
            (crate::tokens::approx_tokens(&"系统".repeat(50)) - 18) as u64
        );
        assert_eq!(bd.summary_tokens, 7);
        // 工具声明 + 名单；只断言下限，免得把 JSON 包装的字节数写死。
        assert!(bd.tools_tokens > 11);
        // 回放对（助手消息含调用参数 + 结果）和本轮刚执行的 `call_1` 都算。
        let args =
            crate::tokens::approx_tokens("kivai_list_dir") + crate::tokens::approx_tokens("{}");
        let results =
            crate::tokens::approx_tokens("文件 A") + crate::tokens::approx_tokens("本轮的结果");
        let assistant = crate::tokens::chat_message_estimate(&messages[2]);
        assert_eq!(bd.replay_tokens, (assistant.total() + results) as u64);
        // 参数和结果分开量：参数只有 assistant `tool_calls` 那一条。
        assert_eq!(bd.replay_args_tokens, Some(args as u64));
    }

    /// TTFT 仍取第一次：后续工具轮次不是用户感知的「等模型开口」。
    #[test]
    fn first_token_ms_still_comes_from_the_first_request() {
        let a = GenStats { first_token_ms: Some(120), ..Default::default() };
        let b = GenStats { first_token_ms: Some(900), ..Default::default() };
        assert_eq!(merge_stats(a, b).first_token_ms, Some(120));
    }

    /// 缺数字的一轮不能把整轮的统计毁掉（Ollama 不给 token 数）。
    #[test]
    fn missing_token_counts_do_not_erase_the_other_round() {
        let with = GenStats {
            output_tokens: Some(10),
            prompt_tokens: None,
            context_tokens: None,
            context_breakdown: None,
            first_token_ms: None,
            duration_ms: 100,
            tokens_per_sec: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            ..Default::default()
        };
        let without = GenStats {
            output_tokens: None,
            prompt_tokens: None,
            context_tokens: None,
            context_breakdown: None,
            first_token_ms: None,
            duration_ms: 200,
            tokens_per_sec: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            ..Default::default()
        };
        let m = merge_stats(with, without);
        assert_eq!(m.output_tokens, Some(10));
        assert_eq!(m.duration_ms, 300);
        // 速率按**相加后**的数字重算：10 token / 0.3 秒 ≈ 33.3。
        // 不是 None——只要有总 token 和总耗时就算得出来，缺的只是「每轮各自的」速率。
        assert_eq!(m.tokens_per_sec, Some(10.0 / 0.3));
    }

    /// 一点 token 数都拿不到时才给 `None`（那说明这家服务商根本不报 token）。
    #[test]
    fn no_token_counts_at_all_means_no_rate() {
        let a = GenStats { output_tokens: None, duration_ms: 100, ..Default::default() };
        let b = GenStats { output_tokens: None, duration_ms: 100, ..Default::default() };
        let m = merge_stats(a, b);
        assert_eq!(m.output_tokens, None);
        assert_eq!(m.duration_ms, 200);
        // 凭空编一个速率比给 None 更糟：状态栏那个数字是用户判断值不值的依据
        assert_eq!(m.tokens_per_sec, None);
    }

    /// 缓存命中和推理明细是跨请求的真实用量，工具轮次里必须累加；
    /// 缺一边就当 0，不影响另一边的成本账。
    #[test]
    fn merge_stats_sums_cache_tokens() {
        let a = GenStats {
            cache_read_tokens: Some(100),
            cache_write_tokens: Some(20),
            reasoning_tokens: Some(7),
            duration_ms: 100,
            ..Default::default()
        };
        let b = GenStats {
            cache_read_tokens: Some(300),
            cache_write_tokens: None,
            reasoning_tokens: Some(5),
            duration_ms: 100,
            ..Default::default()
        };
        let m = merge_stats(a, b);
        assert_eq!(m.cache_read_tokens, Some(400));
        assert_eq!(m.cache_write_tokens, Some(20));
        assert_eq!(m.reasoning_tokens, Some(12));
    }

    /// 缓存漏命中与可复用前缀按请求相加；上下文用量仍看最近一次请求。
    #[test]
    fn merge_stats_sums_cache_misses() {
        let a = GenStats {
            context_tokens: Some(8_000),
            cache_base_tokens: Some(8_000),
            cache_hit_tokens: Some(6_000),
            cache_missed_tokens: Some(1_500),
            cache_miss_count: Some(1),
            ..Default::default()
        };
        let b = GenStats {
            context_tokens: Some(9_000),
            cache_base_tokens: Some(9_000),
            cache_hit_tokens: Some(9_000),
            cache_missed_tokens: Some(0),
            cache_miss_count: Some(0),
            ..Default::default()
        };
        let m = merge_stats(a, b);
        assert_eq!(m.context_tokens, Some(9_000));
        assert_eq!(m.cache_base_tokens, Some(17_000));
        assert_eq!(m.cache_hit_tokens, Some(15_000));
        assert_eq!(m.cache_missed_tokens, Some(1_500));
        assert_eq!(m.cache_miss_count, Some(1));
    }

    /// 一轮里第一次请求当种子、第二次请求算漏命中，最后一起落进 stats。
    #[test]
    fn push_round_records_cache_misses() {
        let mut acc = Acc::default();
        acc.push_round(
            "",
            "",
            GenStats {
                context_tokens: Some(5_000),
                ..Default::default()
            },
            Vec::new(),
            FinishReason::Unknown,
        );
        acc.push_round(
            "",
            "",
            GenStats {
                context_tokens: Some(5_500),
                cache_read_tokens: Some(1_000),
                ..Default::default()
            },
            Vec::new(),
            FinishReason::Unknown,
        );
        let stats = acc.finish().stats.unwrap();
        assert_eq!(stats.cache_base_tokens, Some(5_000));
        assert_eq!(stats.cache_hit_tokens, Some(1_000));
        assert_eq!(stats.cache_missed_tokens, Some(4_000));
        assert_eq!(stats.cache_miss_count, Some(1));
    }

    /// 空白轮次不进最终回答，也不进 thinking。
    #[test]
    fn blank_rounds_are_not_glued_into_the_answer() {
        let mut acc = Acc::default();
        acc.push_round("", "", GenStats::default(), Vec::new(), FinishReason::Unknown);
        acc.push_round(
            "我先看一下目录。",
            "",
            GenStats::default(),
            Vec::new(),
            FinishReason::Unknown,
        );
        acc.push_round("", "嗯……", GenStats::default(), Vec::new(), FinishReason::Unknown);
        acc.push_round(
            "目录里有两个文件。",
            "",
            GenStats::default(),
            Vec::new(),
            FinishReason::Unknown,
        );
        let out = acc.finish();

        assert_eq!(out.text, "我先看一下目录。\n\n目录里有两个文件。");
        assert_eq!(out.thinking, "嗯……");
        assert!(out.traces.is_empty());
        assert!(out.text_tool_call.is_none());
        assert!(out.text_tool_result.is_none());
        assert!(out.error.is_none());
    }

    /// 「写在正文里的工具调用」那段要被**从回答里摘掉**，前面几轮的正文要留着。
    ///
    /// 这段逻辑的形状是「`push_round` 推完、按它的返回值再 `pop` 一次」。返回值要是
    /// 说错了话，`pop` 会误删**上一轮**的真回答，而症状是「回答里少了一段」——
    /// 很难往这儿查。所以在测试里把它钉死。
    #[test]
    fn a_text_shaped_call_is_retracted_from_the_answer() {
        let mut acc = Acc::default();
        acc.push_round(
            "我先看一眼再说。",
            "",
            GenStats::default(),
            Vec::new(),
            FinishReason::Unknown,
        );

        let template = "{{{\"name\": \"kivai_list_dir\", \"arguments\": {\"path\": \"E:\\\\tmp\"}}}\n</tool_call>";
        // 循环里紧接着做的几件事（见 `run_inner`）：先清理，再推，再按返回值 pop
        let text = provider::strip_template_debris(template);
        // 这一块里有真内容（名字和参数），清理一个字都不该动
        assert_eq!(text, template);
        let pushed = acc.push_round(
            &text,
            "",
            GenStats::default(),
            Vec::new(),
            FinishReason::Unknown,
        );
        assert!(pushed);
        acc.text_tool_call = Some(TextToolCall {
            tool: "kivai_list_dir".into(),
            excerpt: flat_excerpt(template),
        });
        if pushed {
            acc.drop_last_round_text();
        }

        let out = acc.finish();
        assert_eq!(out.text, "我先看一眼再说。");
        assert!(out.text_tool_result.is_none());
        let call = out.text_tool_call.expect("没记下来");
        assert_eq!(call.tool, "kivai_list_dir");
        // 取证的那一段压成一行：模板本身是跨行的，留着换行会让它在气泡里散成好几行
        assert_eq!(
            call.excerpt,
            r#"{{{"name": "kivai_list_dir", "arguments": {"path": "E:\\tmp"}}} </tool_call>"#
        );
    }

    /// 一整轮只吐了一块模板残渣：清理之后正文是空的 → 不进 `texts`，`push_round`
    /// 也如实说 `false`，于是 `run_inner` **不会**去 pop——那一下 pop 删掉的就是
    /// 上一轮的正文（上面那个测试的注释里说的就是这个症状）。
    #[test]
    fn a_round_of_pure_debris_does_not_erase_the_previous_round() {
        let mut acc = Acc::default();
        acc.push_round(
            "我先看一眼再说。",
            "",
            GenStats::default(),
            Vec::new(),
            FinishReason::Unknown,
        );

        let text = provider::strip_template_debris("```json\n}\n</tool_call>");
        assert_eq!(text, "", "整轮都是残渣时清理应该只剩空");
        let pushed = acc.push_round(
            &text,
            "",
            GenStats::default(),
            Vec::new(),
            FinishReason::Unknown,
        );
        assert!(!pushed);
        if pushed {
            acc.drop_last_round_text();
        }

        assert_eq!(acc.finish().text, "我先看一眼再说。");
    }

    /// 取证那段有长度上限，超了要**明说**自己掐过——照 `brief` 的规矩，
    /// 掐掉了却不说，读的人会以为那就是全部。
    #[test]
    fn the_excerpt_is_capped_and_says_so() {
        let long = "x".repeat(EXCERPT_CHARS + 50);
        let got = flat_excerpt(&long);
        assert_eq!(got.chars().count(), EXCERPT_CHARS + 1);
        assert!(got.ends_with('…'));
        // 没超就一个字都不加
        assert_eq!(flat_excerpt("短的一段"), "短的一段");
    }

    /// 工具交回的图要能穿过 `run_tool` 回到循环手里；上限是**整轮**的。
    ///
    /// 这里还钉住一条容易写漏的：投了图**之后失败**的那次调用，图不能留在缓冲里
    /// ——不然它们会被下一次调用当成自己的图发出去，正文里的说明对不上。
    #[tokio::test]
    async fn tool_images_come_back_and_the_budget_is_turn_wide() {
        fn image(caption: &str, size: usize) -> CapturedImage {
            CapturedImage {
                source: crate::capture::ImageSource::File,
                caption: caption.into(),
                mime: "image/png",
                width: 1,
                height: 1,
                bytes: vec![0u8; size],
                original: None,
                thumb: vec![0u8; 4],
                files: None,
            }
        }

        struct Shooter;

        #[async_trait::async_trait]
        impl Tool for Shooter {
            fn name(&self) -> &str {
                "kivai_test_shooter"
            }

            fn description(&self) -> &str {
                "测试用：往图片缓冲里投 n 张图"
            }

            fn parameters(&self) -> Value {
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "n": { "type": "integer" },
                        "size": { "type": "integer" },
                        "fail": { "type": "boolean" }
                    }
                })
            }

            fn risk(&self) -> Risk {
                Risk::Read
            }

            async fn run(
                &self,
                args: &Value,
                ctx: &ToolCtx<'_>,
            ) -> std::result::Result<String, ToolFailure> {
                let n = args["n"].as_u64().unwrap_or(1);
                let size = args["size"].as_u64().unwrap_or(16) as usize;
                for i in 0..n {
                    ctx.images.offer(image(&format!("第{i}张"), size))?;
                }
                if args["fail"].as_bool().unwrap_or(false) {
                    return Err(ToolFailure::failed("故意失败"));
                }
                Ok("拿到了。".into())
            }
        }

        let ws = ws();
        let toolset = ToolList::new(vec![Arc::new(Shooter) as Arc<dyn Tool>]);
        let env = AgentEnv {
            confirmer: &crate::tools::confirm::AlwaysAllow,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &toolset,
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };
        let images = ImageBuffer::default();
        let (text, taken) = run_tool(
            &call("kivai_test_shooter", r#"{"n":2}"#),
            &serde_json::json!({ "n": 2 }),
            Some(&ws),
            &env,
            CancellationToken::new(),
            &images,
            &crate::tools::NO_MEDIA,
        )
        .await
        .outcome
        .expect("前两张应当成功");
        assert_eq!(text, "拿到了。");
        assert_eq!(taken.visible.len(), 2, "这次调用新加的图要原样带回来");
        assert_eq!(taken.visible[0].caption, "第0张");
        assert!(taken.generated.is_empty(), "这些是模型可见的图，不是生成图");

        // 工具投了图之后失败：已经投进去的那张**不能**漏给下一次调用
        let err = run_tool(
            &call("kivai_test_shooter", r#"{"n":1,"fail":true}"#),
            &serde_json::json!({ "n": 1, "fail": true }),
            Some(&ws),
            &env,
            CancellationToken::new(),
            &images,
            &crate::tools::NO_MEDIA,
        )
        .await
        .outcome
        .expect_err("工具自己失败");
        assert!(err.message().contains("故意失败"), "实际：{}", err.message());

        let (_, taken) = run_tool(
            &call("kivai_test_shooter", r#"{"n":1}"#),
            &serde_json::json!({ "n": 1 }),
            Some(&ws),
            &env,
            CancellationToken::new(),
            &images,
            &crate::tools::NO_MEDIA,
        )
        .await
        .outcome
        .expect("单张小图照收");
        assert_eq!(taken.visible.len(), 1, "只该拿到这次调用投的那一张：{taken:?}");
        assert_eq!(taken.visible[0].caption, "第0张");

        // 单张就超过上限：收不下
        let big = ImageBuffer::default();
        let err = big
            .offer(image("太大", MAX_IMAGE_BYTES_PER_TURN + 1))
            .expect_err("单张超过上限要拒绝");
        assert!(err.message().contains("图片总量"), "实际：{}", err.message());

        // 工具取回的图不再按张数硬拒：超出的旧图由 `age_tool_images` 换成占位
        let count = ImageBuffer::default();
        let total = MAX_IMAGES_PER_TURN + 3;
        for i in 0..total {
            count.offer(image(&format!("第{i}张"), 16)).unwrap();
        }
        assert_eq!(count.take().len(), total);

        // 生成图不进上下文、没有占位，整轮硬上限仍是 12 张
        let generated = ImageBuffer::default();
        for i in 0..MAX_GENERATED_IMAGES_PER_TURN {
            generated.offer_generated(image(&format!("生成{i}"), 16)).unwrap();
        }
        let err = generated
            .offer_generated(image("再生成", 16))
            .expect_err("第 13 张生成图要拒绝");
        assert!(err.message().contains("这一轮已经生成了"), "实际：{}", err.message());
        assert_eq!(generated.take_generated().len(), MAX_GENERATED_IMAGES_PER_TURN);
    }

    /// 上下文里的工具图片走滑动窗口：最新的一批保留，更早的换成文字占位；
    /// 用户自己附的图不动，重复跑不会重复补说明。
    #[test]
    fn older_tool_images_turn_into_text_placeholders() {
        use crate::domain::ImagePart;
        fn part(tag: u8) -> ImagePart {
            // 4 个 base64 字符 ≈ 3 个原始字节
            ImagePart {
                mime: "image/png".into(),
                data: format!("{tag:04}"),
            }
        }
        let tool_msg = |n: usize, tags: &[u8]| {
            ChatMessage::user_with_images(
                format!("{TOOL_IMAGE_PREFIX}「kivai_screenshot」刚取回的图片：图{n}。请直接看。）"),
                tags.iter().copied().map(part).collect(),
            )
        };
        let mut msgs = vec![
            ChatMessage::user_with_images("看这张", vec![part(9)]),
            ChatMessage::user("工具说的话"),
            tool_msg(1, &[1]),
            tool_msg(2, &[2, 3]),
            tool_msg(3, &[4, 5]),
        ];

        // 窗口 3 张（字节管够）：最新一条的两张 + 上一条较新的那张，共清掉 2 张
        let evicted = age_tool_images_with(&mut msgs, 3, 1024);
        assert_eq!(evicted, 2);
        assert_eq!(msgs[0].images.len(), 1, "用户自己附的图不动");
        assert!(msgs[2].images.is_empty());
        assert!(
            msgs[2].content.contains("较早的 1 张图片已省略"),
            "{}",
            msgs[2].content
        );
        assert_eq!(msgs[3].images.len(), 1);
        assert_eq!(msgs[3].images[0].data, part(3).data, "同一条里留较新的那张");
        assert!(msgs[3].content.contains("较早的 1 张图片已省略"));
        assert_eq!(msgs[4].images.len(), 2);
        assert!(!msgs[4].content.contains("已省略"));
        // 再跑一次没有可清的，也不重复补说明
        assert_eq!(age_tool_images_with(&mut msgs, 3, 1024), 0);

        // 字节窗口：三张各 3 字节，只容得下两张 → 最旧的被清，留的是后两张
        let mut by_bytes = vec![tool_msg(4, &[6, 7, 8])];
        let evicted = age_tool_images_with(&mut by_bytes, 10, 6);
        assert_eq!(evicted, 1);
        assert_eq!(by_bytes[0].images.len(), 2);
        assert_eq!(by_bytes[0].images[0].data, part(7).data);
        assert_eq!(by_bytes[0].images[1].data, part(8).data);
    }

    /// 按需加载：组没装进请求时，直接调用要**自动装上再执行**，而不是先失败
    /// 一次再让模型去 `kivai_load`。装不上（组已不 eligible、到了组数上限）才
    /// 是真失败，原因原样交给模型。
    #[tokio::test]
    async fn a_deferred_tool_loads_its_group_instead_of_failing_first() {
        use crate::deep::registry::ToolSet;
        use crate::tools::catalog::{ActivationState, ToolLoading};

        struct Grouped;

        #[async_trait::async_trait]
        impl Tool for Grouped {
            fn name(&self) -> &str {
                "kivai_test_grouped"
            }
            fn description(&self) -> &str {
                "测试用：一个按需组里的工具"
            }
            fn parameters(&self) -> Value {
                serde_json::json!({ "type": "object" })
            }
            fn is_local(&self) -> bool {
                false
            }
            fn group(&self) -> Option<&str> {
                Some("memory")
            }
            fn required_mode(&self) -> PermissionMode {
                PermissionMode::ReadOnly
            }
            async fn run(
                &self,
                _args: &Value,
                _ctx: &ToolCtx<'_>,
            ) -> std::result::Result<String, ToolFailure> {
                Ok("跑到了。".into())
            }
        }

        let activation = Arc::new(ActivationState::new());
        activation.prepare(ToolLoading::On, false);
        let toolset = ToolSet::local_only()
            .with_activation(activation.clone())
            .with_memory(vec![Arc::new(Grouped) as Arc<dyn Tool>]);
        // 加载前：不在声明里，但注册表里找得到。
        assert!(
            !toolset.specs().iter().any(|s| s.name == "kivai_test_grouped"),
            "还没加载的组不该进请求"
        );
        assert!(toolset.find("kivai_test_grouped").is_some());

        let env = AgentEnv {
            confirmer: &crate::tools::confirm::AlwaysAllow,
            backup_dir: Path::new(""),
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &toolset,
            default_source: ToolSource::Deep,
            outputs: None,
            plan: None,
            relay: None,
            page: None,
            browser: None,
            mode: PermissionMode::Default,
            turn_sink: None,
            summary_sink: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };
        let ws = ws();
        let images = ImageBuffer::default();
        let (text, _) = run_tool(
            &call("kivai_test_grouped", "{}"),
            &serde_json::json!({}),
            Some(&ws),
            &env,
            CancellationToken::new(),
            &images,
            &crate::tools::NO_MEDIA,
        )
        .await
        .outcome
        .expect("直接调用应当自动装组并执行，不该先失败");
        assert_eq!(text, "跑到了。");
        assert!(activation.contains("memory"), "执行时要把它所在的组装上");
        assert!(
            toolset.specs().iter().any(|s| s.name == "kivai_test_grouped"),
            "装好之后，下一轮声明里应该有它"
        );
    }

    // ── 工具图片消息顺序 ──────────────────────────────────────────────

    /// 图片消息必须排在**整批** tool 结果之后。
    ///
    /// 模型一次给多个 tool_calls、其中若干个取回图时，以前是每执行完一个就插一条
    /// 带图 user，那条 user 会夹在两个 tool 消息中间。DeepSeek 直接 400：
    /// 「An assistant message with 'tool_calls' must be followed by tool messages
    /// responding to each 'tool_call_id'」。这条钉住顺序：assistant 与那条 user
    /// 之间只能是 tool。
    #[test]
    fn tool_images_are_appended_after_the_whole_tool_batch() {
        let mut messages = vec![ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: Some(vec![
                ToolCall {
                    id: "call_1".into(),
                    name: "kivai_read_image".into(),
                    arguments: "{}".into(),
                },
                ToolCall {
                    id: "call_2".into(),
                    name: "kivai_read_image".into(),
                    arguments: "{}".into(),
                },
            ]),
            tool_call_id: None,
            thinking: None,
        }];
        for id in ["call_1", "call_2"] {
            messages.push(ChatMessage {
                role: "tool".into(),
                content: "读到了".into(),
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: Some(id.into()),
                thinking: None,
            });
        }

        push_tool_images(
            &mut messages,
            &["kivai_read_image".to_string()],
            &["第一张".to_string(), "第二张".to_string()],
            vec![
                ImagePart { mime: "image/png".into(), data: "AAAA".into() },
                ImagePart { mime: "image/png".into(), data: "BBBB".into() },
            ],
        );

        assert_eq!(
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            ["assistant", "tool", "tool", "user"],
            "图片的 user 消息必须在整批 tool 结果之后"
        );
        let last = messages.last().unwrap();
        assert_eq!(last.images.len(), 2);
        assert_eq!(
            last.content,
            "（这是工具「kivai_read_image」刚取回的图片：第一张；第二张。请直接看。）"
        );
    }

    /// 没有图时一条消息都不加：正常轮次里不该多出一条空的 user 消息。
    #[test]
    fn no_images_means_no_extra_user_message() {
        let mut messages = vec![ChatMessage::user("hi")];
        push_tool_images(&mut messages, &[], &[], Vec::new());
        assert_eq!(messages.len(), 1);
    }

    /// 提醒只在 30、55、75 和之后每 20 轮触发；其他地方一次都不该多出来。
    ///
    /// 这条钉的是**节奏**：`round` 是已完成的工具轮数，不是模型决策次数。
    /// 写错成 `(round - 30) % 5` 之类的旧条件不会报错，只会悄悄多提醒几次——
    /// 那种错在真机上看起来「一切正常」，只是 token 多一点。
    #[test]
    fn progress_nudges_fire_on_the_expected_rounds_and_rotate() {
        for r in [0, 1, 29, 31, 54, 56, 74, 76, 94, 96, 114, 116, 134, 136] {
            assert!(progress_nudge(r).is_none(), "第 {r} 轮不该提醒");
        }
        assert_eq!(progress_nudge(30), Some(NUDGE_FIRST));
        assert_eq!(progress_nudge(55), Some(NUDGE_SECOND));
        assert_eq!(progress_nudge(75), Some(NUDGE_THIRD));
        assert_eq!(progress_nudge(95), Some(NUDGE_PERIODIC[0]));
        assert_eq!(progress_nudge(115), Some(NUDGE_PERIODIC[1]));
        assert_eq!(progress_nudge(135), Some(NUDGE_PERIODIC[2]));
        assert_eq!(progress_nudge(155), Some(NUDGE_PERIODIC[0]));
    }

    /// 六版文案必须彼此不同，而且都不能写「最终回答」。
    ///
    /// 两版一样的话，模型很快就会把它当背景噪音，提醒等于没发；写「如果完成了就
    /// 给最终回答」则会在第 30 轮诱导它提前收尾，把还要几轮的任务截断——这正是
    /// 这个功能最该避免的事。
    #[test]
    fn the_progress_nudges_are_distinct_and_do_not_invite_an_early_finish() {
        let all = [NUDGE_FIRST, NUDGE_SECOND, NUDGE_THIRD]
            .into_iter()
            .chain(NUDGE_PERIODIC)
            .collect::<Vec<_>>();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "两版提醒文案重复了");
            }
            assert!(
                !a.contains("最终回答"),
                "提醒不许写「最终回答」——那会诱导模型提前收尾：{a}"
            );
            // 2026-12-02 收紧后最长 149 字；留一点余量，但别让它再长回去。
            assert!(
                a.chars().count() <= 160,
                "提醒文案又变长了（{} 字）：{a}",
                a.chars().count()
            );
        }
    }
}
