//! 工具层：一个 trait + 四个只读文件工具 + 一个写工具 + 一个精确替换工具
//! + 一个启动应用的 + 一个跑 argv 命令的 + 一个终端兜底（Git Bash 或 PowerShell）的
//! + 四个操作 Windows 界面的（`kivai_ui_*`）。
//!
//! ## 为什么是 trait 而不是一堆函数
//!
//! 因为「工具」要同时提供三样东西：给模型的**声明**（名字、说明、参数 schema）、
//! 给策略层的**属性**（要不要确认、风险等级）、以及**行为**。三者必须一起变——
//! 加一个工具却忘了在别处登记它的 schema，症状是模型永远不知道有这个工具，
//! 而代码看起来完全正常。放一个 trait 里就没有「忘了登记」这回事。
//!
//! ## 纪律：工具层不许 `unwrap` / `expect`
//!
//! `Cargo.toml` 的 release profile 是 `panic = "abort"`：dev 下一个
//! `canonicalize().unwrap()` 只是那次调用报错，release 下**整个应用进程直接死掉**，
//! 用户看到的是窗口凭空消失。而这条纪律在开发时完全看不出来——dev 构建永远正常。
//! 所以路径和 IO 一律 `?` + `map_err` 成人话。
//!
//! ## 硬上限
//!
//! 每个工具的产出都有上限（读 256 KB / 列 500 条 / 搜 200 项）。这不是洁癖：
//! 一份 2 MB 的日志或者一个 `node_modules` 目录能一次把上下文打满，而用户看到的
//! 报错是服务商那句含糊的「超出上下文长度」——完全指不到真正的原因。
//!
//! **截断时必须明说还有多少没给。** 不明说的话，模型会以为自己看到了全部，
//! 然后给出一个自信但错误的总结（「这个目录里只有 12 个文件」）。

pub mod app;
pub mod archive;
pub mod background;
pub mod catalog;
pub mod confirm;
pub mod console_text;
pub mod diff;
pub mod failure;
pub mod read_state;
pub mod result;
pub mod set;

pub use app::App;
pub use archive::{ArchiveAccess, ReadToolResult};
pub use failure::ToolFailure;
pub use set::{ToolBox, ToolList};

use crate::domain::{OutputKind, ToolSpec};
use crate::permission::PermissionMode;
use crate::workspace::Workspace;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 工具的风险等级：**只描述它动的是什么，不决定要不要确认**。
///
/// `Write` 是跟着 `kivai_write_file` 一起加的，`Execute` 跟着 `kivai_launch_app`
/// （第 ④ 步的 `kivai_run_command` 也落在这一档）。2026-10-17 之前，注册表拿它
/// 推「非只读就必须确认」；用户那天把「打开成品应用」整类放行之后，两者分开了：
/// `kivai_launch_app` 仍然是 `Execute`，但 `needs_confirmation()` 是 `false`。
/// 现在它只在测试和（将来的）界面标注里用，所以非测试构建下仍然要
/// `allow(dead_code)`。
///
/// 分了 `Write` 和 `Execute` 两档而不是合成一个「会动东西」：它们动的地方不一样
/// （一个是磁盘、一个是这台电脑上正在跑的东西），而这一层要回答的正是「这次要动的
/// 是哪一档」。
///
/// ⚠️ 这一档**不回答「这一次要不要弹框」**——那是 `needs_confirmation()` 和
/// [`Tool::gate`] 的事。别把白名单或者放行名单挪到这里来，那样判据就有了两处。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Risk {
    /// 只看，不动。
    Read,
    /// 会往用户的磁盘上落东西。
    Write,
    /// 会让这台电脑上**跑起一件事来**（`kivai_launch_app`、`kivai_run_command`、
    /// `kivai_shell`）。
    /// 和 `Write` 分成两档，是因为这两档动的地方不一样：一个是磁盘上的文件，
    /// 一个是这台电脑上正在跑的进程。
    ///
    /// ⚠️ **它不代表「不写磁盘」**——`kivai_run_command` 跑的东西完全可能写盘
    /// （`cargo check` 会写 `target\`，一条被允许的 `git commit` 会改 git 历史）。
    /// 这一档说的是「它做的事不是我能逐字节摆给你看的那一种」，而不是「它不碰盘」。
    Execute,
}

/// 工具作用范围。
///
/// 和 [`Tool::is_local`] 的区别：`is_local` 只回答「要不要工作目录」，
/// 这里回答「属于哪一层」。原生工具现在都是 [`ToolScope::Workspace`]；
/// `Project` 留给项目目录里的扩展，`Global` 留给不需要工作目录的宿主工具。
/// 扩展清单不能自报 scope，由所在目录决定——这是门禁的一部分。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[allow(dead_code)]
pub enum ToolScope {
    /// 不依赖工作目录的宿主工具（MCP / 扩展动作的元数据都落在这一档）。
    Global,
    /// 当前工作目录内的工具；原生 `kivai_*` 全在这里。
    Workspace,
    /// 历史档位：旧版本按项目目录发现的扩展用过。扩展现在全局化，发现层不再产出
    /// 这一档（仍保留变体，免得旧数据/前端枚举断掉）。
    Project,
}

/// 确认策略。**它描述工具怎么问，不替代确认判据。**
///
/// 判据仍然只有一处：[`Tool::needs_confirmation`] + [`Tool::gate`]。这里只是把
/// 现有行为说成可检查的元数据，给管理器/标题栏/扩展适配层看。
///
/// - `Never`：不问。
/// - `Always`：每次调用都进入确认流程。策略层仍可能按「本轮都允许…」放行，
///   但工具自己不做参数级旁路。
/// - `PerCall`：工具可能在 `gate()` 里按参数直接放行（白名单、新建文件、
///   `focus_window`）；没有放行的那一次照常问。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[allow(dead_code)]
pub enum ConfirmationPolicy {
    /// 只读或其他免确认工具。
    Never,
    /// 每次调用都进入确认流程，没有参数级旁路。
    Always,
    /// 是否确认由 `gate()` 按这一次的参数决定。
    PerCall,
}

/// 工具自己的硬上限。`None` 表示「没有这一项」，不是 0。
///
/// 数值必须是正的；`timeout <= max_timeout`。扩展清单只能把宿主的硬顶调低，
/// 不能调高；原生工具用 [`limits`] 模块里的常量填，避免两处各写一个数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ToolLimits {
    pub max_input_bytes: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub max_items: Option<usize>,
    pub timeout: Option<Duration>,
    pub max_timeout: Option<Duration>,
}

/// 一件工具的宿主侧契约元数据。
///
/// 它**不**进 [`ToolSpec`]，也不发给模型：模型只需要知道 name/description/parameters。
/// 这份东西给管理器、标题栏、扩展适配层和一致性测试用。
///
/// `version` 是契约版本（v1 = 1），不是扩展清单里的 SemVer；扩展的展示版本
/// 留在清单/关联表里，别混。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ToolMeta {
    pub id: String,
    pub version: u32,
    pub scope: ToolScope,
    pub risk: Risk,
    pub confirmation: ConfirmationPolicy,
    pub limits: ToolLimits,
}

/// 一条已入库的文本附件。
///
/// `content` 是抽取/截断后的正文；`truncated` 表示入库时就已经截断过（工具也
/// 只能读到这么多），不是「这次输出被截断」。
#[derive(Debug, Clone)]
pub struct AttachmentText {
    pub name: String,
    pub mime: String,
    /// 原文件字节数。
    pub bytes: u64,
    pub truncated: bool,
    pub content: String,
}

/// 一个已入库的音频附件（WAV）。
///
/// 文件已经在应用数据目录的 `attachment-audio/` 下，`path` 是它的位置；工具
/// 按路径读字节，不碰数据库。
#[derive(Debug, Clone)]
pub struct AttachmentAudio {
    pub name: String,
    #[allow(dead_code)] // 目前只用 name 和路径；其余留给以后展示/核对
    pub mime: String,
    /// WAV 文件字节数。
    #[allow(dead_code)]
    pub bytes: u64,
    #[allow(dead_code)]
    pub duration_ms: u64,
    pub path: std::path::PathBuf,
}

/// 会话里文本附件的只读来源（`kivai_read_file` 的 `attachment` 参数用）。
///
/// 和 `OutputSink` / `PageSource` 同一条纪律：工具**不碰数据库**。生产实现在
/// `deep::commands` 里，按会话作用域查询；工具只认这个 trait。拿不到时
/// `kivai_read_file` 明确拒绝按引用读。
pub trait AttachmentSource: Send + Sync {
    fn read(&self, id: &str) -> Result<Option<AttachmentText>, ToolFailure>;

    /// 按 id 取会话里的音频附件（`kivai_transcribe_audio` 的 `attachment` 参数用）。
    /// 默认 `None`：不支持音频来源的实现（测试、子 Agent）不用改。
    fn read_audio(&self, _id: &str) -> Result<Option<AttachmentAudio>, ToolFailure> {
        Ok(None)
    }
}

/// 工具执行时拿得到的东西。
///
/// `cancel` 在这里是**必须的**，不能只在调用方 `tokio::select!` 掉整个 future 就算完：
/// select 掉只是「放手」，工具肚子里那个遍历文件的循环会一直扫到遍历完。用户按了
/// Esc，后台还在扫盘、还在占目录 IO，界面上什么都看不出来——所以检查点必须放进
/// 工具自己的循环里。
///
/// 用法就是 `ctx.cancel.is_cancelled()`，每次迭代调一次；返回 true 就赶紧收工、
/// 把已经拿到的部分交出去。没有包一个 `cancelled()` 方法：包了以后两个写法并存，
/// 而「这个工具检查取消了吗」是要逐个工具看一遍才知道的事。
pub struct ToolCtx<'a> {
    /// 这一轮的工作目录。
    ///
    /// 2026-10-17 起它是 `Option`：MCP 工具与工作目录**并列**，没设工作目录时
    /// 它们照样能用（用户定的层级）。本地文件工具仍然必须有它——拿不到时走
    /// [`ToolCtx::ws`]，得到的是一句「这次对话没有工作目录」，而不是 panic。
    pub workspace: Option<&'a Workspace>,
    /// 这一轮生效的权限档。
    ///
    /// 路径工具用它决定「只允许工作目录范围」还是「整台电脑都可以」
    /// （见 [`Workspace::resolve_scoped`](crate::workspace::Workspace::resolve_scoped)）。
    /// 这个值和 `ToolSet` 过滤、`AgentEnv` 复核用的是同一份——不要在工具里另外
    /// 按 `Risk` 或名字再判一次。
    pub mode: PermissionMode,
    pub cancel: CancellationToken,
    /// 覆盖一个已有文件之前，旧内容备份到哪儿。
    ///
    /// **它不在工作目录里**：备份是 Kivai 自己的账，不是用户想要的产物——
    /// 往用户的工程目录里丢一堆 `xxx.bak` 等于替他制造垃圾，他下次 `ls` 就得先
    /// 分辨哪些是自己的。所以它是 `AppState::db_path` 旁边那个 `backups\`，
    /// 和数据库、日志待在一起（见 `deep::commands` 里接线那一段）。
    ///
    /// 现在只有 `kivai_write_file` 用它。放在这里而不是塞给那一个工具，是因为
    /// 「备份放哪儿」是**应用级的决定**（要跟着数据目录走），不该由某个工具自己猜。
    pub backup_dir: &'a Path,
    /// 能启动的应用名单（`kivai_launch_app` 用）。
    ///
    /// 由调用方**先扫好**再传进来，和 `backup_dir` 同一个理由：扫开始菜单要读环境变量
    /// 和目录，那是应用级的事；工具这一层不该自己去猜 `%APPDATA%` 在哪，更不该在执行
    /// 的时候现场去扫一遍（那会让「弹框里显示的那个程序」和「真的启动的那个」变成
    /// 两次独立的计算）。
    ///
    /// 空切片是**合法的值**（而且默认就是它）——它表示「这一轮一个能启动的都没有」，
    /// 于是启动工具对任何名字都答「找不到」。fail-closed：名单没送到，工具就用不了，
    /// 而不是放宽成「随便启动点什么」。
    pub apps: &'a [App],
    /// 模型登记产出时往哪儿投（`kivai_output` 用）。
    ///
    /// **不是数据库句柄**：工具这一层不碰库，离线单测里给 `None` 就行。生产路径上
    /// 是一个内存缓冲（[`OutputBuffer`](crate::deep::output::OutputBuffer)），
    /// 一轮结束后由调用方带着消息 id 一起落库——这样工具执行时不必知道
    /// 「这一轮的助手消息 id 是多少」（那要等正文生成完才有）。
    pub outputs: Option<&'a dyn OutputSink>,
    /// 这次对话的执行计划（`kivai_plan` 用）。
    ///
    /// 和 `outputs` 同一条纪律：工具不直接拿数据库句柄，只认这一个 trait。
    /// 生产实现是 `deep::plan::PlanRuntime`；基础对话、子 Agent、内部调用一律
    /// `None`——那些场景要么没有深度AI，要么「执行者」不该改计划。
    pub plan: Option<&'a dyn crate::plan::PlanAccess>,
    /// 外部任务中转（`kivai_relay_*` 用）。
    ///
    /// 只有中转插件开着、并且这一轮是**主对话**时才给 `Some`：子 Agent、后台
    /// 做梦、压缩、扩展转发一律 `None`——派活是主对话的决定，不能让子 Agent
    /// 自己再往外派。
    pub relay: Option<&'a dyn crate::relay::RelayAccess>,
    /// 这一轮这次调用收集到的图片（截图 / 读图片文件）。
    ///
    /// 和 `outputs` 同一条纪律：工具只往缓冲里投，不碰数据库；循环在
    /// `run_tool` 返回时把这一份取走，下一轮请求把它作为一条 user 消息发给模型。
    /// 工具签名仍然是 `Result<String, ToolFailure>`——图片是**附加产物**，
    /// 不值得为它把每个工具的实现都改一遍。
    pub images: &'a dyn ImageSink,
    /// 媒体工具（图像 / 视频）的进度与产物落点。
    ///
    /// 只有 agent 的工具循环会给 `Some`；直接调工具的测试、扩展转发一律 `None`。
    /// 拿不到时媒体工具照常生成，只是没有进度、视频入口不会落进轨迹——所以
    /// 生产路径必须给。
    pub media: Option<&'a dyn MediaSink>,
    /// 用户浏览器里当前活动标签页的**只读**来源（`kivai_read_page` 用）。
    ///
    /// 只有深度AI 的**用户轮次**、并且这一轮用户消息明确提到浏览器/网页时才给
    /// `Some`（判据在 `deep::tools::page::user_asked`）。基础联网循环、做梦、
    /// 压缩、扩展 UI 转发、所有后台/内部模型调用一律 `None`——
    /// **这是「模型不主动看」的结构性保证，不是靠提示词自觉。**
    pub page: Option<&'a dyn PageSource>,
    /// 完全权限下模型驱动浏览器工具的通道（`kivai_browser` 用）。
    ///
    /// **只有这一轮生效档是 [`PermissionMode::Full`] 时才是 `Some`**；其余档一律
    /// `None`。和 `kivai_browser` 的 `required_mode` 是同一条判据的两道执行点——
    /// 不按工具名或 `Risk` 另判一遍。默认权限/仅可查看下，模型既看不到这个工具，
    /// 也拿不到这个通道。
    pub browser: Option<&'a dyn BrowserControl>,
    /// 这一轮的工具目录。只有启用按需加载时才是 `Some`；`kivai_load` 用它
    /// 校验并写入会话的加载状态。普通工具不看它。
    pub catalog: Option<&'a dyn crate::tools::catalog::ToolCatalog>,
    /// 后台命令的落点（`kivai_run_command` 的 `background` 和
    /// `kivai_command_task` 用）。
    ///
    /// 只有深度AI 的主循环给 `Some`：基础联网循环没有命令工具，子 Agent 的
    /// 命令也不该活过它自己那一轮（那会让主对话停不掉一个自己不知道的任务）。
    /// 拿不到时后台那一档直接拒绝——fail-closed，而不是悄悄改回前台同步等。
    pub background_tasks: Option<&'a dyn background::BackgroundTasks>,
    /// 写工具把「改之前 / 改之后」交到这里，界面就能在每一行工具调用下面
    /// 展开一份 unified diff。
    ///
    /// **它不发给模型**：模型已经拿到了工具自己的文字结果，再回灌整份 diff 只是
    /// 重复计费。生产路径上 agent 的工具循环每次调用新建一个；测试和直接调工具的
    /// 地方给 `None`（照样落盘，只是没有 diff）。
    ///
    /// 具体怎么渲染、攒多少、超限怎么说，都在 [`diff`] 里；工具只调
    /// `fs_common::record_diff`，不自己拼 diff 文本。
    pub diffs: Option<&'a diff::DiffBuffer>,
    /// 这个会话读过哪些文件（[`read_state::ReadState`]）。
    ///
    /// `kivai_read_file` 用它做「同参数同 mtime 的重复读取直接回一句没变」，
    /// 写/改/补丁工具落盘后作废对应的那一条。压缩后重新摆文件内容也用它。
    /// 拿不到时（测试、扩展 UI 转发）去重关闭，行为退回到改动前。
    pub read_state: Option<&'a read_state::ReadState>,
    /// 这个会话里用户附过的文本（`kivai_read_file` 的 `attachment` 参数用）。
    ///
    /// **只有深度AI 的主对话轮次给 `Some`**：附件正文存在库里，但工具不碰数据库，
    /// 只按 id 从这个来源取。基础对话、子 Agent、压缩/做梦等内部调用一律 `None`
    /// ——它们要么根本没有文件工具，要么不该看见父会话的附件。
    pub attachments: Option<&'a dyn AttachmentSource>,
    /// 本地文字识别引擎（`kivai_ocr_image` 用，`kivai_read_file` 读扫描版 PDF
    /// 也走它）。
    ///
    /// 由轮次开始时的 [`crate::ocr::active_service`] 解析一次；`None` = 没有可用
    /// 的识别提供方，工具要照实告诉模型去「模型 → 文字识别模型」里配置。
    /// 引擎本身是惰性的：第一次识别才载入模型。
    pub ocr: Option<Arc<dyn crate::document::PageOcr>>,
    /// 音频文件转写后端（`kivai_transcribe_audio` 用）。
    ///
    /// 由轮次开始时的 [`crate::voice::active_service`] 解析一次，提供方选择和
    /// 语音输入同一套（本地插件优先、云端兜底），但不受语音输入主开关影响。
    /// `None` = 没有可用的语音提供方，工具要照实告诉模型去「模型 → 语音识别模型」
    /// 里配置。
    pub audio_asr: Option<Arc<dyn crate::voice::file_transcribe::AudioFileTranscriber>>,
}

/// 浏览器页面的只读快照。
pub struct PageSnapshot {
    pub url: String,
    pub title: String,
    /// 正文。调用方已经按上限截断过；可能为空（纯图片页）。
    pub text: String,
    /// 正文被截断过没有。工具要据此告诉模型「还有内容没给你」。
    pub truncated: bool,
}

/// 模型读用户浏览器页面的唯一通道。
///
/// 实现只有 `browser::BrowserRegistry` 一个：它按用户最后操作的那个浏览器
/// 取活动标签，再让 WebView2 跑一段**固定脚本**把文字取回来。
///
/// 这个通道本身仍然**只读**：不导航、不点击、不输入。完全权限下另有
/// [`BrowserControl`] 负责导航和标签页，两者是刻意分开的——读页面要不要用户
/// 明示（[`crate::deep::tools::page::user_asked`]）和「能不能驱动浏览器」不是
/// 同一件事，不能因为开了完全权限就悄悄合并。
#[async_trait::async_trait]
pub trait PageSource: Send + Sync {
    async fn current_page(&self) -> Result<PageSnapshot, ToolFailure>;
}

/// 完全权限下模型能对浏览器工具做的一个动作。
///
/// 只覆盖浏览器工具栏本来就有的操作（地址、前进/后退/刷新、标签页）。**没有**
/// 点击页面元素、输入文字、执行页面脚本——那些不是增加一个枚举值就能安全做到的，
/// 等真要做时得单独设计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserAction {
    /// 在当前活动标签打开一个地址（没有标签时先建一个）。
    OpenUrl { url: String },
    /// 新建一个标签；给了地址就顺便打开。
    NewTab { url: Option<String> },
    Back,
    Forward,
    Reload,
    /// 列出当前浏览器工具的标签页和活动标签。
    ListTabs,
    /// 切到指定标签。
    SwitchTab { tab_id: String },
    /// 关掉指定标签。
    CloseTab { tab_id: String },
}

/// 模型驱动浏览器工具的通道。
///
/// **只有完全权限**下才会被递进 [`ToolCtx`]（`send_message_deep` 按生效档决定）。
/// 实现只有 `browser::BrowserRegistry` 一个；它只操作已经打开的浏览器工具，
/// 自己不会创建那个界面进程。
#[async_trait::async_trait]
pub trait BrowserControl: Send + Sync {
    /// 执行一个动作，返回给模型看的文本（做了什么、当前标签是什么）。
    async fn control_browser(&self, action: BrowserAction) -> Result<String, ToolFailure>;
}

/// 工具往这一轮交回图片的落点。
///
/// 上限由实现决定（一次调用能带几张、总共多少字节）。超了返回失败，让模型知道
/// 「这一轮图片太多」，而不是悄悄丢掉一张。
pub trait ImageSink: Send + Sync {
    fn offer(&self, image: crate::capture::CapturedImage) -> Result<(), ToolFailure>;

    /// 工具生成了一张图——**只给用户看，不回灌给模型**。
    ///
    /// 默认实现是拒绝（fail-closed）：认不出的落点不能悄悄把生成图当成
    /// 「模型可见的图」塞进请求；那会让纯文本对话模型收到图片输入而整轮 400。
    /// 生产路径由 `agent` 的 `ImageBuffer` 覆盖，放进单独的 `generated` 列表。
    fn offer_generated(
        &self,
        _image: crate::capture::CapturedImage,
    ) -> Result<(), ToolFailure> {
        Err(ToolFailure::failed("这个落点不能接收生成的图片。"))
    }
}

/// 不收图片的落点。测试里的只读 `ToolCtx` 用它——那些工具本来就不产图。
///
/// `cfg(test)`：生产路径上每个 `ToolCtx` 拿到的都是 agent 那一轮的真缓冲
/// （`ImageBuffer`），这个空落点只在测试里顶位。不加的话出包（release）会报
/// 「从未构造/从未使用」——测试 cfg 里用到的类型，release 编译时看不见。
#[cfg(test)]
pub struct NoImages;

/// 上面那个的常驻实例，方便各处的测试 `ToolCtx` 直接借用。
#[cfg(test)]
pub static NO_IMAGES: NoImages = NoImages;

#[cfg(test)]
impl ImageSink for NoImages {
    fn offer(&self, _image: crate::capture::CapturedImage) -> Result<(), ToolFailure> {
        Err(ToolFailure::failed("这次工具调用不能交回图片。"))
    }
}

/// 媒体工具的进度/产物落点。生产实现是 `agent` 那一轮的事件通道。
///
/// 两个方法都不返回结果：进度和产物是**展示用**的附加信息，发不出去不该让
/// 一次真的生成被判失败。
pub trait MediaSink: Send + Sync {
    /// `progress` 是 0–100；不知道具体百分比时传 `None`，只靠 `note` 说明。
    fn progress(&self, progress: Option<u32>, note: &str);

    /// 产出了一个可以打开/复述的本地文件。
    fn artifact(&self, artifact: crate::domain::MediaArtifact);
}

/// 不接收进度和产物的落点。测试里的 `ToolCtx` 用它顶位。
#[cfg(test)]
pub struct NoMedia;

#[cfg(test)]
pub static NO_MEDIA: NoMedia = NoMedia;

#[cfg(test)]
impl MediaSink for NoMedia {
    fn progress(&self, _progress: Option<u32>, _note: &str) {}
    fn artifact(&self, _artifact: crate::domain::MediaArtifact) {}
}

/// 一件产出的草稿：工具验证完路径之后交给调用方的东西。
#[derive(Clone, Debug, PartialEq)]
pub struct OutputDraft {
    pub kind: OutputKind,
    pub title: String,
    pub summary: Option<String>,
    /// 规范化后的绝对路径。
    pub path: String,
    /// 小写路径，仅用于全局去重。
    pub path_key: String,
}

/// 登记的落点。生产实现是内存缓冲，测试里可以是任何东西。
pub trait OutputSink: Send + Sync {
    fn offer(&self, draft: OutputDraft) -> Result<(), ToolFailure>;
}

impl<'a> ToolCtx<'a> {
    /// 本地文件工具要的那个工作目录。没有就是一句拒绝，不是 panic。
    ///
    /// 为什么到这一步才判：`run_tool` 已经在派发前按「本地还是 MCP」分过一次
    /// （本地工具没有工作目录根本不会被列出来），这里只是给那些**直接**调工具
    /// 实现的测试兜底——`panic = "abort"` 下，`expect` 会让整个应用消失。
    pub fn ws(&self) -> Result<&'a Workspace, ToolFailure> {
        self.workspace.ok_or_else(|| {
            ToolFailure::denied(
                "这次对话没有工作目录，所以文件工具一个都用不了。\
                 去「设置 → 通用设置」里设一个，或者改用 MCP 工具。",
            )
        })
    }

    /// 只读工具和它们测试用的那个：不涉及备份、也不涉及启动应用。
    ///
    /// `backup_dir` 给的是**空路径**，不是某个临时目录：真要走到备份那一步，
    /// `""` 下面没有目录、复制一定失败，于是那次写被拒（见 `fs_write::backup`）
    /// ——fail-closed，而不是悄悄落进某个相对路径。
    ///
    /// `apps` 同理给空切片：名单空 = 什么也启动不了。要用真名单的测试得自己
    /// 拼一个 `ToolCtx`（`launcher` 那几条就是这么做的）。
    #[cfg(test)]
    pub fn reading(workspace: &'a Workspace, cancel: CancellationToken) -> Self {
        Self::test_ctx(Some(workspace), cancel)
    }

    /// 测试用：**没有**工作目录的 ctx。附件读取不归工作目录管，就得用这种。
    #[cfg(test)]
    pub fn without_workspace(cancel: CancellationToken) -> Self {
        Self::test_ctx(None, cancel)
    }

    #[cfg(test)]
    fn test_ctx(workspace: Option<&'a Workspace>, cancel: CancellationToken) -> Self {
        Self {
            workspace,
            mode: PermissionMode::Default,
            cancel,
            backup_dir: Path::new(""),
            apps: &[],
            outputs: None,
            plan: None,
            relay: None,
            images: &NO_IMAGES,
            media: None,
            // 测试里永远拿不到用户浏览器页面：没有用户，也就没有「用户要求他看」。
            page: None,
            // 测试环境按默认权限算，浏览器控制通道不存在。
            browser: None,
            // 测试里不做按需加载：所有工具直接可用。
            catalog: None,
            // 测试里没有后台任务登记处：后台那一档会被明确拒绝。
            background_tasks: None,
            // 只读工具的测试不关心 diff；写工具的测试要验它时自己拼一个。
            diffs: None,
            // 测试里不记读取状态：去重关闭，每次读都拿全文。
            read_state: None,
            // 测试里没有会话附件：按引用读会明确拒绝。
            attachments: None,
            // 测试里没有识别引擎：OCR 工具走「没有提供方」那条错路。
            ocr: None,
            audio_asr: None,
        }
    }

    /// 测试用：让这个 ctx 带上读取状态，验证去重。
    #[cfg(test)]
    pub fn with_read_state(mut self, state: &'a read_state::ReadState) -> Self {
        self.read_state = Some(state);
        self
    }

    /// 测试用：让这个 ctx 带上会话附件，验证按引用读取。
    #[cfg(test)]
    pub fn with_attachments(mut self, source: &'a dyn AttachmentSource) -> Self {
        self.attachments = Some(source);
        self
    }

    /// 我们自己的写工具改了文件：作废这个文件的读取记录。
    ///
    /// 判据在 [`read_state::ReadState`] 里（路径键怎么算），这里只是把
    /// 「解析后的路径 → 比对键」这一步接上，写工具不用各自拼一遍。
    pub fn invalidate_read(&self, path: &Path) {
        if let Some(state) = self.read_state {
            state.invalidate(&read_state::key(path));
        }
    }
}

#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    /// 给模型看的名字。本地工具统一带 `kivai_` 前缀，MCP 工具带 `mcp__` 前缀
    /// ——两者都在同一张声明表里，前缀是模型分辨它们的最短线索。
    ///
    /// 返回 `&str` 而不是 `&'static str`：MCP 工具的名字是运行时才有的
    /// （服务器名 + 工具名）。本地工具照样返回字面量，一行都不用改。
    fn name(&self) -> &str;

    /// 给模型看的说明。写清楚它**能做什么、不能做什么**——
    /// 「不能读工作目录之外的路径」这种话必须写上，否则模型会一遍遍试。
    fn description(&self) -> &str;

    /// 是不是**本机**的工具（要工作目录的那一种）。
    ///
    /// 默认是。MCP 工具和扩展动作覆盖成 `false`——它们和工作目录**并列**，没有
    /// 工作目录时照样可能能用。`agent::run_tool` 用它决定「没有工作目录要不要拦」；
    /// 扩展动作里真正读写文件/跑程序的那几条，由它们自己在执行时调 `ctx.ws()` 拒绝。
    ///
    /// 不用名字前缀（`kivai_` / `mcp__`）来判断：那是给模型看的分辨线索，
    /// 不是门禁判据；拿显示用的东西当安全判断，改一个措辞就会改掉谁能跑。
    fn is_local(&self) -> bool {
        true
    }

    /// 这一轮里，这个工具能不能和**相邻的**只读调用一起并发执行。
    ///
    /// 默认 `false`，fail-closed：只有明确声明过的工具才会被并行派发。
    ///
    /// 判据不是 `Risk::Read`：只读只说明「它不改用户的东西」，不说明「它可以和
    /// 别的调用同时跑」。比如列窗口/截图/读浏览器页面都要碰一个共享的外部状态，
    /// 同时跑会让结果互相错位；只有纯粹读本机文件的那几个（列目录、读文件、
    /// 搜文件、按内容搜）才覆写成 `true`。
    ///
    /// 并行只发生在**同一轮里连续的一段**：中间夹了一个要确认/要写的工具，
    /// 后面的调用仍然按顺序来——否则「先读后写」的意图会被打乱。
    fn parallel_safe(&self) -> bool {
        false
    }

    /// 这个工具执行时**可能改动工作目录里的文件**，所以真正跑它之前要留一份检查点。
    ///
    /// 默认 `false`，fail-closed 的方向和 [`Tool::parallel_safe`] 一样：只有明确
    /// 会落盘的工具才覆写成 `true`。判据**不是** `Risk`——跑命令/终端是 `Execute`
    /// 但确实可能改文件，启动应用是 `Execute` 却不会；界面动作、截图、读网页也
    /// 都不碰文件。按风险档推的话，用户每点一次按钮都要扫一遍整个工作目录。
    fn mutates_files(&self) -> bool {
        false
    }

    /// 执行这个工具**至少**需要哪一档权限。
    ///
    /// 默认 `Default`：这是 fail-closed 的默认值——新工具忘了声明时，它在仅可查看
    /// 下不会出现，而不是意外获得只读权限。只读工具（列/读/搜、看画面、读网页、
    /// 联网）自己覆写成 [`PermissionMode::ReadOnly`]。
    ///
    /// 这是权限分类的**唯一**来源：`ToolSet` 按它过滤，`agent::run_tool` 按它复核。
    fn required_mode(&self) -> PermissionMode {
        PermissionMode::Default
    }

    /// 参数的 JSON Schema，原样进请求体。
    fn parameters(&self) -> Value;

    /// 这个工具属于哪一层。落库、封存、记忆抽取都照它分（见 `ToolSource`）。
    ///
    /// 默认是深度AI 的本机工具；联网那两个覆写成 [`ToolSource::Web`]，于是
    /// 「关掉深度AI 就封存用过工具的轮次」不会把一轮联网查询也封存掉。
    fn source(&self) -> crate::domain::ToolSource {
        crate::domain::ToolSource::Deep
    }

    /// 按需加载时属于哪个组。`None` = core，永远常驻。
    ///
    /// 组是**请求侧**的概念：它只决定 schema 什么时候进 `tools`，不参与权限
    /// 或能力判断。扩展按 `ext:<包 id>` 分组，MCP 按 `mcp:<服务器 id>` 分组。
    fn group(&self) -> Option<&str> {
        None
    }

    /// 组在索引里给人看的名字。默认就是组 id；扩展/MCP 覆写成包名/服务器名。
    fn group_label(&self) -> Option<&str> {
        self.group()
    }

    /// 落进 `ToolTrace.arguments` 的那份参数。
    ///
    /// 默认原样保留（连非法 JSON 也留——那正是要留痕的情况）。工具自己覆写它，
    /// 用来**丢掉不该长期留在库里的参数**：比如 `kivai_web_fetch` 的 `prompt`
    /// 是模型临时生成的检索意图，只服务于这一次抓取，没有留痕价值。
    ///
    /// 判据跟着工具实现走，不按 `source` 或名字前缀分派：模型编出来的工具名在
    /// `agent::execute_one` 里会回退到这一轮的默认 source，按 source 清洗会误伤。
    fn trace_arguments(&self, _args: Option<&Value>, raw: &str) -> String {
        raw.to_string()
    }

    /// 执行前要不要用户确认。
    ///
    /// 只读工具一律 `false`（看文件不该被打断——那会把「看一眼」变成一件要人盯着的
    /// 事，用户很快就会开始无脑点允许，而那正是这道闸门失效的样子）。
    ///
    /// 会动东西的工具**默认应当** `true` 并实现 [`Tool::ask`]；但用户明确放行的
    /// 类别可以 `false`——本版只有「启动开始菜单里的成品应用」这一类
    /// （2026-10-17 定的，见 `launcher`）。免确认不等于放宽「能启动什么」。
    fn needs_confirmation(&self) -> bool {
        false
    }

    /// **这一次**调用要不要用户点一下——要问的话，把要摆出去的那份一起带出来。
    ///
    /// ## 判据只有这一处
    ///
    /// 默认实现就是老行为，一个字不差：不需要确认的工具直接 `Pass`，需要的就把
    /// [`Tool::ask`] 的结果包起来。所以 `fs_write` **一行都不用改**。
    ///
    /// 只有「同一个工具里，有的调用要问、有的不要」时才覆写它——现在只有
    /// `kivai_run_command` 是这种：白名单里的只读命令不问，其余都问。
    ///
    /// ## 覆写它的两条纪律
    ///
    /// 1. **算的必须是 `run()` 里那同一个东西。** 跑命令覆写它时会先算出那个
    ///    `Plan`：白名单判的是它、框里摆的是它、`run()` 跑的还必须是它。分开算的话，
    ///    「框里显示的命令」和「真正跑的命令」迟早分家（`launcher::pick` 顶上那段
    ///    讲的就是这个）。
    /// 2. **不许和 `needs_confirmation()` 打架。** 那条是**工具级**的宣言（这个工具
    ///    会不会问人），这一条是**调用级**的结论：说了不问的工具，哪一次都不许突然
    ///    问起来。默认实现天然守这一条；覆写的人得自己守（`kivai_run_command` 的
    ///    测试里钉着）。
    ///
    /// ## 返回 `Err` 就是拒绝，而且不弹框
    ///
    /// 判白名单要先解析参数，解析不出来时给的是 `Err`——`policy::confirm` 直接短路
    /// 成拒绝：既不执行，也不会拿一个残缺的东西去问用户。
    ///
    /// 顺带一句：`needs_confirmation()` 的语义没变，还是「这个工具会不会问」。
    /// 注册表那条 `confirmation_matches_the_auto_pass_list` 按它核对放行名单，
    /// 覆写 `gate()` 不会影响它——一个「有时候不问」的工具仍然属于「会问」那一类。
    fn gate(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<confirm::Gate, ToolFailure> {
        if !self.needs_confirmation() {
            return Ok(confirm::Gate::Pass);
        }
        Ok(confirm::Gate::Ask(self.ask(args, ctx)?))
    }

    /// 给用户看的「这次要干什么、动哪个文件」。**需要确认的工具必须实现它。**
    ///
    /// 启动应用现在不需要确认，所以 `launcher` 不再实现它。
    ///
    /// 默认实现是**拒绝**：一个说 `needs_confirmation() == true` 却说不清自己要干什么
    /// 的工具，结果是「用不了」，不是「弹一个没有名字的框让用户盲点允许」。
    /// 这也顺带保证了「先有可显示的东西，才有确认框」这个次序。
    ///
    /// 收 `&ToolCtx` 而不是只收参数：写工具要在这里把路径**解析成绝对路径**、
    /// 判断目标是不是已经存在——那些都得先有工作目录。所以 `agent::run_tool` 里
    /// 「有没有工作目录」这一关**排在确认之前**。
    fn ask(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<confirm::Ask, ToolFailure> {
        let _ = (args, ctx);
        Err(ToolFailure::denied(format!(
            "「{}」需要你确认才执行，但它说不清自己要干什么，所以我不能动它。",
            self.name()
        )))
    }

    /// 风险等级。
    ///
    /// 现在只有测试在读（注册表的 `confirmation_matches_the_auto_pass_list`），
    /// 所以非测试构建下这里仍然要 `allow(dead_code)`；等界面要给每个工具标
    /// 「只读/会写」时，这行就该删了。
    #[allow(dead_code)]
    fn risk(&self) -> Risk {
        Risk::Read
    }

    /// 工具属于哪一层。
    ///
    /// 默认沿用 [`Tool::is_local`]：本地工具是 `Workspace`，MCP/自定义这类
    /// 不需要工作目录的是 `Global`。项目目录里的扩展适配器会覆写成 `Project`。
    /// **不要**用名字前缀判断——前缀是给模型看的，不是门禁判据。
    #[allow(dead_code)]
    fn scope(&self) -> ToolScope {
        if self.is_local() {
            ToolScope::Workspace
        } else {
            ToolScope::Global
        }
    }

    /// 确认策略。默认从 [`Tool::needs_confirmation`] 推：会问就是 `Always`，
    /// 不问就是 `Never`。`gate()` 里能按参数直接放行的工具（写文件的新建、
    /// 命令白名单、`focus_window`）覆写成 `PerCall`。
    #[allow(dead_code)]
    fn confirmation(&self) -> ConfirmationPolicy {
        if self.needs_confirmation() {
            ConfirmationPolicy::Always
        } else {
            ConfirmationPolicy::Never
        }
    }

    /// 工具自己的上限。默认不声明；有明确常量的工具覆写它，把数抄到
    /// [`limits`] 一处，不要在执行代码和元数据里各写一遍。
    #[allow(dead_code)]
    fn limits(&self) -> ToolLimits {
        ToolLimits::default()
    }

    /// 拼成宿主侧契约元数据。
    ///
    /// 默认实现让原生工具**一行不改**就有完整的 meta；只有需要更准确的范围、
    /// 确认策略或限额的工具才覆写上面三个方法。`ToolSpec` 仍然只装模型需要的
    /// name/description/parameters，这两份东西不要混。
    #[allow(dead_code)]
    fn meta(&self) -> ToolMeta {
        ToolMeta {
            id: self.name().to_string(),
            version: 1,
            scope: self.scope(),
            risk: self.risk(),
            confirmation: self.confirmation(),
            limits: self.limits(),
        }
    }

    /// 拼成给模型的声明。默认实现就够，除非有工具需要额外处理。
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters(),
        }
    }

    /// 干活。
    ///
    /// 成功时返回**给模型看的文本**（会被包进 `<result>` 里回灌，见
    /// `deep::prompt` 的注入防护说明），失败时返回 [`ToolFailure`]。
    ///
    /// 参数用 `&Value` 而不是 `Value`：工具要读的是某几个键，没有理由把整份
    /// 参数吃掉——而且 agent 循环在调用之后还要拿它写轨迹。
    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure>;
}

/// 所有工具共用的上限。放一处，改的时候只需要想一次。
pub mod limits {
    /// 一次读文件最多读多少字节
    pub const READ_BYTES: usize = 256 * 1024;
    /// 一次列目录最多列多少条
    pub const LIST_ENTRIES: usize = 500;
    /// 一次搜文件最多返回多少条
    pub const SEARCH_RESULTS: usize = 200;
    /// 搜文件最多访问多少条目录项。这个才是防「跑太久」的那道闸——
    /// 结果数封顶只限制了**产出**，遍历本身可以一直跑下去。
    pub const SEARCH_VISIT: usize = 20_000;

    /// 按内容搜（`kivai_grep`）默认最多返回多少处匹配。
    ///
    /// 2026-12-03 从 200 提到 250：和「先定位再读」配套。一次多给 50 条往往
    /// 就够模型直接挑中目标，省掉一轮缩小范围的搜索；再多则会被回灌上限截掉。
    pub const GREP_RESULTS: usize = 250;
    /// 模型能用 `max_results` 调到的最多匹配数。
    pub const GREP_RESULTS_MAX: usize = 500;
    /// 一次按内容搜最多打开读多少个文件。
    pub const GREP_FILES: usize = 5_000;
    /// 一次按内容搜最多读多少字节。文件数封的是「打开次数」，这个封的是
    /// 「真读了多少」——5000 个 1 MB 的文件和 5000 个 1 KB 的文件不是一回事。
    pub const GREP_SCAN_BYTES: usize = 64 * 1024 * 1024;
    /// 单个文件超过这个大小就不读。日志、压缩包、数据库读进来只会把时间
    /// 花在不可能有用的东西上。
    pub const GREP_FILE_BYTES: usize = 2 * 1024 * 1024;
    /// 每处匹配前后最多带几行上下文。
    pub const GREP_CONTEXT_MAX: usize = 5;
    /// 给模型的输出最多摆多少行（含上下文行）。
    pub const GREP_OUTPUT_LINES: usize = 1_500;
    /// 给模型的输出最多多少字节。行数和字节数两道都要有：一行可以很长。
    pub const GREP_OUTPUT_BYTES: usize = 128 * 1024;
    /// 一次写文件最多写多少字节；`kivai_edit_file` 的旧片段/新片段也各用这个上限
    /// （替换之后的整份文件另有 [`BACKUP_BYTES`] 封顶）。
    ///
    /// 一次写文件最多写多少字节。
    ///
    /// 这个数**同时**是确认框能完整显示的上限——不是两处各定一个数。用户要看的
    /// 就是会落盘的那份内容，看得完的东西才谈得上「看过了」；一个只需要滚三屏的
    /// 预览框，用户点确认的时候其实什么都没看。所以超了这个数就**明说写不了**，
    /// 让模型分几次写，而不是默默截一段给他看。
    pub const WRITE_BYTES: usize = 64 * 1024;

    /// 一次 `kivai_edit_file` 批量 edits 的总输入最多多长。
    ///
    /// 1 MB，比 [`WRITE_BYTES`] 大得多：一次可以带多条替换片段，每条各自守住
    /// [`WRITE_BYTES`]。这个数封的是**模型这一侧输入的体量**；改完之后的整份内容
    /// 另有 [`BACKUP_BYTES`] 封顶。
    pub const EDIT_BATCH_BYTES: usize = 1024 * 1024;

    /// 覆盖之前，备份**旧文件**的上限。
    ///
    /// 比 [`WRITE_BYTES`] 大得多，因为量的是两件不同的事：那个量的是「用户要看的
    /// 预览」，这个量的是「要把旧东西整个抄一份」。超过 8 MB 就拒覆盖，
    /// 理由有两条，缺一不可：
    ///
    /// 1. **备份是复制，复制一个几百 MB 的文件要好几秒**，而用户这时候正盯着一个
    ///    确认框，界面上没有任何进度可说——看起来就是卡住了；
    /// 2. 到了这个体量，那多半**不是一份能让人读懂的文本**（数据库、磁盘镜像、
    ///    日志、虚拟机盘），而这道闸门的前提是「用户看得清自己点了什么」。
    ///    看不见的东西谈不上确认，那时该给的是「这个我不能覆盖」，不是一份备份。
    pub const BACKUP_BYTES: u64 = 8 * 1024 * 1024;

    /// 覆盖时，把旧内容**开头**这么多字符摆给用户看。
    ///
    /// 和 [`WRITE_BYTES`] 一样，这个数就是「用户实际能看到多少旧内容」——
    /// 不是两处各定一个数。看开头就够判断「这是不是我以为的那个文件」，
    /// 而超出部分会**明说没显示**（见 `fs_write::peek`）：不明说的话，用户会以为
    /// 那份文件就这么长，然后对着一个看着眼熟的片段点下去。
    pub const OVERWRITE_PEEK: usize = 4 * 1024;

    /// 一条命令的 stdout / stderr **各自**最多留多少字节。
    ///
    /// 一条流一份，不是两条合用一份：`cargo` 的产物（`stdout`）和诊断（`stderr`）
    /// 是两份不同的东西，合用的话一份把额度吃掉，另一份就什么都留不下了——
    /// 而真正的错误往往在**被挤掉的那一份**里。
    ///
    /// 64 KB ≈ 一千行，够看完整的编译报错。
    pub const CMD_OUTPUT_BYTES: usize = 64 * 1024;

    /// 一条命令默认跑多久就杀掉。
    ///
    /// 120 秒是拿 `cargo check` 量出来的：这台机器上全量检查几十秒，改了之后
    /// 增量几秒。留一倍余量，够一次冷编译，又不至于让用户对着一个卡住的界面
    /// 干等太久。模型可以按 `timeout_ms` 调小或调大，上限见 [`CMD_TIMEOUT_MAX`]。
    pub const CMD_TIMEOUT_DEFAULT: std::time::Duration = std::time::Duration::from_secs(120);

    /// 一条命令最多能跑多久——**模型要的再大也是这个数**。
    ///
    /// 十分钟。存在的理由不是安全，是**用户还坐在那儿**：这个工具是同步等的，
    /// 界面上那一条会一直转着。要跑更久的（全量 `cargo test`、下依赖）走
    /// `kivai_run_command` 的 `background` 那一档，那条上限是
    /// [`BACKGROUND_TIMEOUT_MAX`]。
    pub const CMD_TIMEOUT_MAX: std::time::Duration = std::time::Duration::from_secs(600);

    /// 后台命令默认跑多久。
    ///
    /// 三十分钟。够一次全量测试、装依赖或者起一个开发服务器；再长的话用户
    /// 多半已经忘了有这件事，而它还在吃 CPU/端口。
    pub const BACKGROUND_TIMEOUT_DEFAULT: std::time::Duration =
        std::time::Duration::from_secs(30 * 60);

    /// 后台命令最多能跑多久——**模型要的再大也是这个数**。
    ///
    /// 和前台那档不同，这一档不是「用户还坐在那儿等」，而是「让一件事在后台
    /// 跑着，但别让它变成永久孤儿」。到点必须整棵进程树杀掉。
    pub const BACKGROUND_TIMEOUT_MAX: std::time::Duration =
        std::time::Duration::from_secs(30 * 60);

    /// 同一时刻最多几个后台任务在跑。
    ///
    /// 8 个。这个数不是并发能力，是**别让模型一次开一堆服务器**：每一个都可能
    /// 占端口、吃内存，而用户只看到界面里多出几行不知道在干什么的任务。
    pub const BACKGROUND_TASKS_MAX: usize = 8;

    /// 后台任务最多保留多少条记录（含已经结束的）。
    ///
    /// 结束的任务留着是为了「回头看结果」；但不可能无限留——超出的从最老的
    /// 已结束任务开始删。正在跑的永远不删（删了就没有人能停它）。
    pub const BACKGROUND_KEEP: usize = 12;

    /// 后台命令每条流保留多少字节（**只留尾部**）。
    ///
    /// 128 KB。后台输出通常是「一屏一屏往前滚」的，最需要看的是最近那一段；
    /// 头尾各留一半的算法在这里不合适——开发服务器启动时那几行早就没用了，
    /// 而最新的报错永远在末尾。
    pub const BACKGROUND_OUTPUT_BYTES: usize = 128 * 1024;

    /// `kivai_command_task` 一次最多等多久。
    ///
    /// 60 秒。模型刚起一个任务就想看结果时，可以等一小会儿；但一次工具调用
    /// 不该在这上面停几分钟——那是前台命令的语义，不是后台的。
    pub const BACKGROUND_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(60);

    /// 子进程已经退出之后，**最多再等多久**让它那两条管道读完。
    ///
    /// 正常情况是立刻（进程一退，管道写端就关了，读那边立刻 EOF）。留这个上限是因为
    /// 有一种形状会挂住：子进程自己退了，但它留下的**孙子进程**还攥着管道的写端
    /// （`taskkill /T` 杀树时漏掉的那种），于是读永远不返回。等不到就直接拿已经读到
    /// 的那部分——**一条转着不动的界面比一份不完整的输出糟得多**。
    pub const CMD_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

    /// 一条命令的参数加起来最多多长。
    ///
    /// 远低于 Windows 自己的上限（三万多个字符），理由是那句上限给出来的错很难查：
    /// `CreateProcess` 只会含糊地说「命令行太长」，谁也说不清是哪一段长出去的。
    /// 到了 8 KB 就不是「一条命令」了——那多半是模型把一整份文件塞进了参数里，
    /// 那时候它要的是写文件（`kivai_write_file`），不是跑命令。
    pub const CMD_ARGS_BYTES: usize = 8 * 1024;
}

/// 从参数里取一个字符串。缺了或者类型不对都给一句人话。
pub fn arg_str(args: &Value, key: &str) -> Result<String, ToolFailure> {
    match args.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.trim().to_string()),
        Some(Value::String(_)) => Err(ToolFailure::failed(format!("参数 {key} 是空的。"))),
        Some(other) => Err(ToolFailure::failed(format!(
            "参数 {key} 该是个字符串，收到的是 {other}。"
        ))),
        None => Err(ToolFailure::failed(format!("缺参数 {key}。"))),
    }
}

/// 从参数里取一段**正文**（写文件的内容）。
///
/// 和 [`arg_str`] 有两处**故意的**不同：
///
/// - **空串是合法值**。清空一个文件是一个明确的操作，而且弹窗里看得见（用户对着
///   一个空框点确认）。用 `arg_str` 的话它会被判成「参数是空的」——那是把一个
///   合法的操作当成错误。
/// - **不 `trim`**。要写的内容里，行首行尾的空白就是内容的一部分：少一个缩进、
///   多一个空行，用户下次打开文件时都看得见。
pub fn arg_text(args: &Value, key: &str) -> Result<String, ToolFailure> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(ToolFailure::failed(format!(
            "参数 {key} 该是个字符串，收到的是 {other}。"
        ))),
        None => Err(ToolFailure::failed(format!("缺参数 {key}。"))),
    }
}

/// 从参数里取一个可有可无的字符串。
pub fn arg_str_opt(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 从参数里取一个可有可无的正整数。
///
/// 小数、负数、字符串一律当成「没给」而不是报错：小模型把 `from_line` 写成
/// `"1"` 或 `1.0` 很常见，为这个让整次调用失败不值得——它想要的显然是第一行。
pub fn arg_usize_opt(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|v| v as usize)
}

/// 把一个目录项的大小说成人话。
pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.1} GB", b / GB)
    }
}
