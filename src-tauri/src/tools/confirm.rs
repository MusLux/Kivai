//! 确认闸门：动用户东西**之前**，把事情原样摆给他看，等他点一下。
//!
//! ## 为什么是一层 trait，而不是直接调前端
//!
//! 因为 agent 循环不收 `AppState`（理由见 [`super::agent`] 模块文档第 1 条：循环不碰
//! 数据库，所以它能在没有 app 的情况下离线测）。而确认这件事天生要摸前端——推事件、
//! 等回应。trait 把这两半切开：
//!
//! - **问什么**：本模块。[`Ask`] 就是弹窗里会显示的那几行字，加上分类用的
//!   [`AskKind`]。
//! - **怎么问**：`deep::commands::FrontendConfirmer`（推 `ToolConfirm` 事件，
//!   等 `confirm_tool` 命令回来）。
//!
//! 于是 agent 的测试塞一个 [`AlwaysAllow`] 进去，整条路（关卡 → 工具 → 写盘）离线跑通。
//!
//! ## fail-closed，方向只有一个
//!
//! 谁写了 `needs_confirmation() == true` 的工具却忘了接线，结果会是「这个工具用不了」，
//! 而不是「静默写了一个文件」：[`Tool::ask`](super::tools::Tool::ask) 的默认实现是
//! **报错**，而这里的 `ask` 一旦答不上来，[`policy::confirm`](super::policy::confirm)
//! 一律按拒绝收场。这个方向不能反过来——一次没有用户的写入是不可逆的，而一个用不了的
//! 功能只是不好用。
//!
//! 同理，[`Confirmer::ask`] 的三种非「允许」结局——用户点了拒绝、用户中断了这一轮、
//! 等了太久没回应——**全部按拒绝处理**，一个都不许当成默认放行。

use super::failure::ToolFailure;
use super::{Tool, ToolCtx};
use crate::permission::PermissionMode;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// 可以被「确认策略」插件免掉的那一档确认。
///
/// 它**只描述确认框属于哪一类**——不描述能力、也不描述风险等级。由工具在
/// [`Ask::scope`] 里自己声明，是「这一下算哪一档」的唯一出处：`AskKind` 是界面
/// 决定怎么摆的判据，不能兼职（`AskKind::Extension` 一档同时涵盖读/写/HTTP）。
///
/// ## 新增一档要同时改三处
///
/// 这里、`docs/extension-format.md` 的 scope 表、前端 `types.ts` 的联合类型。
/// 三处对不齐时症状是「清单里写了一个没人认识的名字」——那种错会在加载时整包
/// 拒掉（`EXT_POLICY_SCOPE_UNKNOWN`），不会静默变成「开着但什么也没放行」。
///
/// ## 这不是「能力」
///
/// 策略插件只能把「问不问」降级成「记不记」，不能把「不能」变成「能」：路径边界、
/// 程序黑名单、扩展能力授权、`requires_window`、门禁，全都在 [`Ask`] 之前判完，
/// 策略根本碰不到。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum AutoScope {
    /// Kivai 覆盖已有文件 / 精确改写。新建文件本来就不问，不占一档。
    KivaiWrite,
    /// Kivai 跑一条程序（`kivai_run_command`）。白名单里的 `git status` 等本来不问。
    KivaiCommand,
    /// Kivai 的终端（`kivai_shell`）。终端能做任何事，这一档风险最高。
    KivaiShell,
    /// Kivai 操作正在运行的窗口（点击 / 设值 / 发按键）。聚焦窗口本来不问。
    KivaiUi,
    /// 调用 MCP 服务器上的工具。
    McpCall,
    /// 扩展动作写文件。
    ExtWrite,
    /// 扩展动作发 HTTP 请求。
    ExtHttp,
    /// 扩展动作跑程序（`run` 动作；随 v1.1 一起上线）。
    ExtRun,
}

impl AutoScope {
    pub const ALL: [Self; 8] = [
        Self::KivaiWrite,
        Self::KivaiCommand,
        Self::KivaiShell,
        Self::KivaiUi,
        Self::McpCall,
        Self::ExtWrite,
        Self::ExtHttp,
        Self::ExtRun,
    ];

    /// 清单里写的名字（`policy.auto_approve` 的值、审计表的 `scope` 列）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KivaiWrite => "kivai.write",
            Self::KivaiCommand => "kivai.command",
            Self::KivaiShell => "kivai.shell",
            Self::KivaiUi => "kivai.ui",
            Self::McpCall => "mcp.call",
            Self::ExtWrite => "ext.write",
            Self::ExtHttp => "ext.http",
            Self::ExtRun => "ext.run",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value)
    }

    /// 授权框里的中文名。
    pub fn label(self) -> &'static str {
        match self {
            Self::KivaiWrite => "改文件",
            Self::KivaiCommand => "跑程序",
            Self::KivaiShell => "终端",
            Self::KivaiUi => "操作界面",
            Self::McpCall => "调用 MCP 工具",
            Self::ExtWrite => "扩展写文件",
            Self::ExtHttp => "扩展发网络请求",
            Self::ExtRun => "扩展跑程序",
        }
    }

    /// 授权框里的一句说明：**具体覆盖什么**。用户要判断的是这一句，不是名字。
    pub fn detail(self) -> &'static str {
        match self {
            Self::KivaiWrite => "Kivai 覆盖已有文件、精确改写其中的一段。新建文件本来就不问。",
            Self::KivaiCommand => {
                "Kivai 直接启动一个程序并等它跑完。白名单里的只读命令（git status、git diff 等）本来就不问；cargo check 会执行项目代码，要确认。"
            }
            Self::KivaiShell => {
                "Kivai 用终端执行任意命令：删文件、装东西、改系统设置、联网都能做。这是风险最高的一类。"
            }
            Self::KivaiUi => "Kivai 点击、设值、向正在运行的窗口发按键。只是把窗口带到前台本来就不问。",
            Self::McpCall => "Kivai 调用 MCP 服务器上的工具。那台服务器能看到什么、会不会写东西，Kivai 管不了。",
            Self::ExtWrite => "扩展自己的动作在工作目录里写文件。",
            Self::ExtHttp => "扩展自己的动作向已经写死在清单里的地址发 HTTP 请求。",
            Self::ExtRun => "扩展自己的动作启动程序并等它跑完。",
        }
    }

    /// 授权框里的风险档。`kivai.shell` 单独一档，默认不勾。
    pub fn risk(self) -> &'static str {
        match self {
            Self::KivaiShell => "最高",
            Self::KivaiCommand | Self::McpCall | Self::ExtRun => "高",
            _ => "中",
        }
    }

    /// 授权框默认勾不勾。只有终端默认不勾：它不受任何结构约束。
    pub fn default_on(self) -> bool {
        self != Self::KivaiShell
    }
}

/// 这次要用户点头的是什么事。
///
/// ⚠️ **弹窗里看到的就是这里给的这份**。写盘用的目标路径和内容必须和它同源
/// （`tools::fs_write::target_of` 一处算出来给两边用）：分开算的话，两者可以对不上，
/// 而那就是「用户看着 A 点了确认，写下去的是 B」——这类 bug 在界面上完全看不出来。
///
/// [`Ask::kind`] 是**判别这一档的唯一出处**（界面照它决定标题和摆哪几块内容）。
/// 别的字段都是**内容**，不是判据：`existing` 有值当然说明这是覆盖，但「有没有值」
/// 不该再被当成第二个判据——两处判据就有对不上的一天，而那一天的症状是框长成
/// 「写一个新文件」的样子、落盘时却盖掉了一个文件。
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    /// 一行话，说清要干什么、动哪个文件（**绝对路径**：用户得能在资源管理器里对上）。
    pub summary: String,
    /// 会写进文件的内容。**逐字节**就是要落盘的那份，不是摘要。
    ///
    /// 对 [`AskKind::Create`] / [`AskKind::Overwrite`] 是**整份文件**；
    /// 对 [`AskKind::Edit`] 是**替换成的新片段**，不是整份结果。
    ///
    /// 空串在这里不代表「写一个空文件」——那是 [`AskKind::Create`] 的事。
    /// 界面按 `kind` 决定摆不摆这块，不按这个字符串空不空。
    pub preview: String,
    /// **覆盖 / 修改**的时候：被替换掉的那段旧文字。新建时是 `None`。
    ///
    /// 对 [`AskKind::Overwrite`] 是旧文件的开头一段（见
    /// [`fs_write`](super::tools::fs_write) 里 `peek` 的说明）；对 [`AskKind::Edit`]
    /// 是**将被替换掉的旧片段原文**。
    ///
    /// 这份和 [`Ask::preview`] 是一对：一个是**要没的**，一个是**要来的**。
    /// 只摆新的那份，用户看的是一个「没有上下文的新文件」——他没法判断这次改动
    /// 到底动了什么。所以覆盖/修改这一类必须两个都给。
    ///
    /// 它由工具和 `kind` 一起算出来，所以两者不会互相矛盾。**它只是要摆出来的
    /// 那份内容**，判别用 [`Ask::kind`]。
    pub existing: Option<String>,
    /// 这是哪一档动作（见 [`AskKind`]）。由**工具**说了算：只有它知道这次动的是
    /// 新文件、已有文件，还是要跑一条命令。
    pub kind: AskKind,
    /// 用户点「本轮都允许」的时候，这一下记在什么下面、按钮上写什么；`None` =
    /// **这一档不给这个按钮**。
    ///
    /// 它是「这一档要不要给按钮」的**唯一判据**，而且前后端用的是同一个：后端照它
    /// 决定记不记账（`commands::FrontendConfirmer::grant`），界面照它决定画不画。
    /// 分开判就有「按钮在这儿、点了没用」的一天，而那种分歧最难查。
    ///
    /// key 和文案装在同一个 [`RoundGrant`] 里，是为了避免「记账记的是 A、按钮写的是
    /// B」——用户对着一句范围点下去，后端必须记的就是那个范围。文案要把范围说全：
    /// 放行的是**这一类调用**，不是「再点一次同一个动作」。
    pub grant: Option<RoundGrant>,
    /// 用户点「**总是允许**这个工具」时，这一下记成哪条规则；`None` = 不给这个按钮。
    ///
    /// 它和 [`Ask::grant`] 是两种不同的授权，别合并：
    ///
    /// - `grant` 是**这一轮**的类别/程序名，活在 `FrontendConfirmer` 的对象里，
    ///   换一轮（用户下一句）自然清零；
    /// - `persist` 是**跨轮**的一条规则，写进 `mcp.json` 的 `permissions.allow`，
    ///   用户想收回就删文件里那一行。
    ///
    /// 本版只有 MCP 工具给（值是它的线上名 `mcp__服务器__工具`）。本地动作
    /// （写文件、终端、界面、跑命令、扩展动作）最多只给本轮放行——跨轮
    /// 「以后都不问」只留给用户在配置里亲自连的 MCP 工具。
    pub persist: Option<String>,
    /// 这一档属于哪个**自动放行范围**（确认策略插件用）；`None` = 永远不参与策略。
    ///
    /// 默认是 `None`，这是 fail-closed 的方向：新加一个确认点却忘了声明范围，
    /// 结果只是「策略放行不了它」＝ 照旧弹框，而不是「静默免确认」。
    ///
    /// 由**工具**在算 `Ask` 的地方填，和 `grant` / `persist` 同一条纪律：判据只有
    /// 一处。不要按工具名在确认层反查——`ext__id__action` 这类名字里看不出动作
    /// 是读、是写还是会发请求。
    pub scope: Option<AutoScope>,
}

/// 「本轮都允许」这一下记在什么下面。
///
/// 不合成一个 `bool` 的两种粒度：
///
/// - **按程序名**（[`GrantKey::Program`]）：跑命令那一档。放行 `cargo` 之后
///   `cargo build` 不再问，而 `git commit` 照旧问——它们能做的事差得远，
///   「这两个算同一类」不是用户说过的话。
/// - **按工具自己定义的范围**（[`GrantKey::Scope`]）：终端按目录、界面按窗口、
///   MCP 工具按工具名、写文件按「文件改动」一类。范围字符串由工具自己算，
///   这一层只把它当成一个不透明的 key 比较——它不解释范围，也不替工具猜。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GrantKey {
    /// 按程序名（[`program::bare_name`](super::program::bare_name) 折过的裸名、小写）。
    Program(String),
    /// 工具自己定义的本轮放行范围（opaque）。
    ///
    /// 同一轮里 key 相等就命中。工具必须把范围写全，例如：
    /// `shell:E:\项目`、`ui:标题="记事本"，pid=1234`、`mcp__demo__echo`、`files`。
    Scope(String),
}

/// 一次「本轮都允许」：记在什么下面，以及按钮上写什么。
///
/// 两个字段必须一起给、一起判。拆成两个 `Option` 的话，迟早出现
/// 「key 有值、文案没有」或者反过来——而前者会让用户对着一个空按钮点头，
/// 后者会让后端记下一个界面上没写过的范围。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundGrant {
    pub key: GrantKey,
    /// 按钮文案。要把范围说全——用户点的是「这一类」，不是「再点一次刚那个」。
    pub label: &'static str,
}

/// 这次调用**要不要先问用户**——要问的话，把要摆出去的那份一起带出来。
///
/// ## 它比 `needs_confirmation()` 多了什么
///
/// [`Tool::needs_confirmation`](super::tools::Tool::needs_confirmation) 收不到参数，
/// 所以它只回答得了「**这个工具**会不会问人」，回答不了「**这一次**问不问」。
/// `kivai_run_command` 要的恰恰是后一种：白名单里的 `git status` 不问，
/// `cargo check` 要问——同一批参数里的一个字段决定了答案。
///
/// 更要紧的是**计算次数**。老顺序是「先问一句要不要问，再算一遍要摆什么」——两遍。
/// 跑命令这两遍都会去解析程序名、找 exe、判白名单，于是就有分家的一天，而那一天
/// 的症状正是这个框唯一要防的事：框里写着 `git status`，跑起来的是别的。
/// 所以 [`Tool::gate`](super::tools::Tool::gate) 把这两件事合成一次——要么 `Pass`，
/// 要么连答案一起交出去。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Gate {
    /// 直接跑，不问。
    Pass,
    /// 先摆给用户看，他点头才跑。
    Ask(Ask),
}

/// 这一轮里，用户点「本轮都允许」时放行的是哪一档。
///
/// 2026-10-21 用户把确认粒度整体放宽了一次：不再要求「每一次都由用户看着」，
/// 而是「同一个范围本轮只问一次」。判据仍然是 [`Ask::grant`] 这一个字段；
/// 各工具把范围算成 [`GrantKey`]，界面只负责把 `RoundGrant::label` 画出来。
///
/// 各种类的范围：
/// - 写文件：新建**根本不问**（`WriteFile::gate` 直接放行）；覆盖和精确替换共用
///   `files` 这个 scope，一次点击覆盖两类。
/// - 跑命令：按程序名。
/// - 终端：按工作目录。
/// - MCP 工具：按工具名。
/// - 操作界面：按窗口；`focus_window` **根本不问**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AskKind {
    /// 建一个新文件。
    ///
    /// `WriteFile::gate` 对「目标还不存在」这一档直接 `Pass`——新建不会盖掉任何
    /// 已有内容，用户 2026-10-21 把这一类放行了。这个变体留着是因为 `ask()` 仍要
    /// 能描述它（测试、以及将来 gate 改回要问时），不是一条还能走到的确认路径。
    Create,
    /// 盖掉一个已经存在的文件。用户点头之前会看到它现在的内容。
    ///
    /// 有「本轮都允许」：覆盖和精确替换共用 [`GrantKey::Scope`] `files`，
    /// 按钮文案是「本轮都允许所有文件改动」。没有「总是允许」。
    Overwrite,
    /// 改一个已有文件里的一段（`tools::fs_edit`）：**精确替换**，文件其余部分不动。
    ///
    /// 用户点头之前会看到**将被替换掉的旧片段**和**替换成的新片段**，两段都逐字。
    /// 和覆盖共用 `files` 这个本轮 scope；没有「总是允许」。
    Edit,
    /// 跑一条命令（`tools::run_command`）。用户点头之前会看到**逐字的命令行**，
    /// 加上解析后的程序绝对路径和它要在哪个目录里跑。
    ///
    /// 它有「本轮都允许」，放行粒度是**程序名**（放行 cargo 不等于放行 git）。
    Run,
    /// 调一个 **MCP 服务器**上的工具。
    ///
    /// 它有两种放行，语义分开：
    /// - [`Ask::grant`]：本轮按**这个工具**放行（`mcp__服务器__工具`），换工具照问；
    /// - [`Ask::persist`]：跨轮「总是允许这个工具」，写进 `mcp.json` 的
    ///   `permissions.allow`。
    ///
    /// 仍然没有「本轮允许整台服务器」——放行一个工具说明不了同一台服务器上另一个
    /// 工具要做什么。
    Mcp,
    /// 用**终端**（Git Bash 或 PowerShell）执行一条命令（`tools::shell`）。
    ///
    /// 有「本轮都允许这个目录里的终端命令」（按工作目录）；换目录照问。
    /// 终端能做任何事——删、移、装、改系统设置、联网——所以放行的范围只到
    /// 「这一个目录、这一轮」，不是「终端这个工具以后都不问」。没有「总是允许」。
    ///
    /// 用户点头之前看到的是**逐字的命令**；固定包装（UTF-8、退出码）由代码写死。
    Shell,
    /// 操作一个正在运行的 Windows 应用（`tools::ui::act`）：聚焦、点击、设值、
    /// 发按键。
    ///
    /// `focus_window` **根本不问**（只是把窗口带到前台）。点击 / 设值 / 发按键有
    /// 「本轮都允许操作这个窗口」（按窗口标题 + PID）：同一个窗口里的连续动作
    /// 只问第一次，换窗口照问。没有「总是允许」——窗口关掉之后同一个标题可能
    /// 属于另一个进程，跨轮放行没有可靠的身份。
    ///
    /// 只读的列窗口 / 列控件 / 等待不走这一档（它们根本不确认）。
    Ui,
    /// 执行一个**扩展动作**（`ext__<扩展id>__<动作id>`）。
    ///
    /// 写/HTTP 每次调用都会走这里；只读动作只有清单写了
    /// `confirmation: "always"` 才走。扩展 v1 **两种放行都不给**：`grant` 和
    /// `persist` 都是 `None`——动作的范围由用户写的清单决定，宿主不替它发
    /// 「本轮/以后都不问」的通行证。
    ///
    /// 确认框里摆的是这次真正会执行的东西：写入动作的绝对路径和逐字内容（覆盖时
    /// 还有旧文件开头），HTTP 的方法、URL 和请求体。和原生工具同一条纪律：
    /// 框里显示的和执行必须是同一次计算结果。
    Extension,
    /// 用**图像 / 视频模型**生成一样东西（`kivai_generate_image` /
    /// `kivai_generate_video`）。
    ///
    /// 默认会弹确认框，因为它是一次花钱的外部调用；但放行规则和别的档一样：
    /// **「完全权限」和「本轮全部允许」都会跳过它**（用户 2026-10-31 定的）。
    /// 它自己没有 `grant` / `persist`，所以框里不会出现按接入点或按模型的
    /// 「本轮都允许」「总是允许」。
    Media,
}

impl AskKind {
    /// 这一档在**线上**叫什么（`StreamEvent::ToolConfirm` 的 `kind` 字段）。
    ///
    /// 只此一份：界面拿它决定标题、摆哪几块内容、显示哪几个按钮。写成两处的话，
    /// 一处改了另一处没改，症状是**每个框都长成同一副样子**——而它显示错的那些字
    /// 恰恰是用户点允许之前唯一能看的东西。
    ///
    /// 拼写由 `domain.rs` 那条形状测试钉着（它和 `types.ts` 的镜像是一对）。
    pub fn wire(self) -> &'static str {
        match self {
            AskKind::Create => "create",
            AskKind::Overwrite => "overwrite",
            AskKind::Edit => "edit",
            AskKind::Run => "run",
            AskKind::Mcp => "mcp",
            AskKind::Shell => "shell",
            AskKind::Ui => "ui",
            AskKind::Extension => "extension",
            AskKind::Media => "media",
        }
    }
}

/// 谁来问用户。
///
/// `async` 和 `&CancellationToken` 都是必须的：等用户点的时候，他可能按 Esc 中断
/// （取消令牌）、也可能干脆走开了（超时）。两种都不是允许。
#[async_trait::async_trait]
pub trait Confirmer: Send + Sync {
    /// 把 [`Ask`] 摆给用户，回「他允许了没有」。
    ///
    /// `Err` 表示**问不出去**（前端没了、事件发不出去…）。调用方按拒绝处理。
    async fn ask(
        &self,
        tool: &str,
        brief: &Ask,
        cancel: &CancellationToken,
    ) -> Result<bool, ToolFailure>;
}

/// 「这个循环里没有用户可问」——基础对话里**只挂了联网工具**的那一轮用它。
///
/// 联网工具 `needs_confirmation() == false`，正常永远走不到 `ask`。真走到了
/// （有人往这一路塞了一个会动东西的工具）就**拒绝**，而不是默认放行：
/// fail-closed 的方向不能因为「理论上到不了」而反过来。
///
/// 2026-10-30 起它**不再是基础循环唯一的选择**：那一轮如果真的发出媒体生成工具，
/// 会换成真正的 `deep::commands::FrontendConfirmer`（生成默认要点确认，用户点过
/// 「本轮全部允许」后这一轮不再问）。这里拒绝的语义不变——只是它现在只覆盖
/// 「联网那一半」。
pub struct DenyAll;

#[async_trait::async_trait]
impl Confirmer for DenyAll {
    async fn ask(
        &self,
        _tool: &str,
        _brief: &Ask,
        _cancel: &CancellationToken,
    ) -> Result<bool, ToolFailure> {
        Ok(false)
    }
}

/// 没有人在屏幕前时的确认器：**完全权限照旧放行，其余一律拒绝**。
///
/// 用在后台自动续聊和子 Agent 两处：运行时没有人能点头，不能弹框（等待会白等到
/// 超时，还可能在用户回来时突然冒出一个框）。但「完全权限」是用户给这一档的
/// **长期授权**，它的含义本来就是「不再问」——替主对话做事时不该比用户亲自发
/// 消息时更窄。别的档位下没有可问的人，fail-closed：拒绝，由模型自己绕路或在
/// 回复里说明。
///
/// 传给子 Agent 的档位必须已经取过 `min(主对话档位, 定义天花板)`——天花板不是
/// 完全权限时这里收不到 `Full`，不会把授权放大。
pub struct FullOnlyConfirmer {
    mode: PermissionMode,
}

impl FullOnlyConfirmer {
    pub fn new(mode: PermissionMode) -> Self {
        Self { mode }
    }
}

#[async_trait::async_trait]
impl Confirmer for FullOnlyConfirmer {
    async fn ask(
        &self,
        _tool: &str,
        _brief: &Ask,
        _cancel: &CancellationToken,
    ) -> Result<bool, ToolFailure> {
        Ok(self.mode == PermissionMode::Full)
    }
}

/// 「谁问都拒」。
///
/// 生产路径上不该出现它（`commands` 那条路一律用 `FrontendConfirmer`），所以它和
/// [`AlwaysAllow`] 一样是**测试用**的——`cfg(test)` 钉着这句话：哪天有人在一段真代码里
/// 拿它顶上，编译不过，他只能去写一个真的确认者。
///
/// 它存在的理由不是「方便」：测试里要有一条没有任何用户的路（agent 循环的一半测试
/// 都在这一档上），而那条路必须是「什么都不会被允许」。fail-closed 这个方向本身就是
/// 被测的东西。
#[cfg(test)]
pub struct AlwaysDeny;

#[cfg(test)]
#[async_trait::async_trait]
impl Confirmer for AlwaysDeny {
    async fn ask(
        &self,
        _tool: &str,
        _brief: &Ask,
        _cancel: &CancellationToken,
    ) -> Result<bool, ToolFailure> {
        Ok(false)
    }
}

/// 「谁问都允」——**只给测试用**。
///
/// 有它才能测「用户允许的时候，文件真的写下去、内容一字不差」。没有这个方向的话，
/// 测试只能证明「拒绝了不会写」，而拒绝那条路本来就不可能写出东西来。
#[cfg(test)]
pub struct AlwaysAllow;

#[cfg(test)]
#[async_trait::async_trait]
impl Confirmer for AlwaysAllow {
    async fn ask(
        &self,
        _tool: &str,
        _brief: &Ask,
        _cancel: &CancellationToken,
    ) -> Result<bool, ToolFailure> {
        Ok(true)
    }
}

/// 确认关卡：**要用户点头的工具，在这儿等他那一下。**
///
/// 顺序就是三行：不用问的直接放行（[`Tool::gate`] 的 `Pass`）；要问的，工具在
/// 同一个 `gate` 里已经把「这次要干什么」算好了（`Ask`），这一层只管把它摆给用户。
///
/// `ctx` 是必须的：`ask()` 要拿它算「这次动的是哪个文件」——写工具的预览得是绝对
/// 路径、得知道目标是不是已经存在，那两件事都要先有工作目录。
///
/// 工具报的错原样传下去，不在这里改。唯一的例外是 [`Confirmer::ask`] **自己**出错
/// （前端没了、事件发不出去、用户按了 Esc、等到超时）：那不是工具的判定，一律按
/// `Denied` 处理——这时候还没轮到执行那一步，说「执行了但失败」是句谎话。
pub async fn confirm(
    tool: &dyn Tool,
    args: &Value,
    ctx: &ToolCtx<'_>,
    asker: &dyn Confirmer,
) -> Result<(), ToolFailure> {
    let brief = match tool.gate(args, ctx)? {
        Gate::Pass => return Ok(()),
        Gate::Ask(brief) => brief,
    };

    match asker.ask(tool.name(), &brief, &ctx.cancel).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(ToolFailure::denied(format!(
            "你没有允许这一步，所以「{}」没有执行——什么东西都没动。\
             不要重试同一个动作（换个文件名、换个路径也一样会被拦），\
             也不要在回话里说你已经做完了；跟用户说一声你需要他允许什么，等他决定。",
            tool.name()
        ))),
        Err(ToolFailure::Denied(m)) => Err(ToolFailure::denied(m)),
        Err(ToolFailure::Failed(m)) => Err(ToolFailure::denied(format!(
            "「{}」没有执行：{m}",
            tool.name()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **这九串字是界面认的全部**（`types.ts` 的 `ToolAskKind` 镜像）。
    ///
    /// 少一个或者拼错一个字母，症状不是报错：`kind` 到了界面变成一个谁也认不出的
    /// 字符串，于是那个框要么长成默认的那一副样子，要么干脆不显示内容块——
    /// 而它显示的恰恰是用户点允许之前唯一能看的东西。所以这里逐字钉死。
    ///
    /// 顺带保证九档**互不相同**：两档撞成同一个名字的话，覆盖框会显示成新建框。
    #[test]
    fn the_wire_names_are_the_ones_the_frontend_knows() {
        assert_eq!(AskKind::Create.wire(), "create");
        assert_eq!(AskKind::Overwrite.wire(), "overwrite");
        assert_eq!(AskKind::Edit.wire(), "edit");
        assert_eq!(AskKind::Run.wire(), "run");
        assert_eq!(AskKind::Mcp.wire(), "mcp");
        assert_eq!(AskKind::Shell.wire(), "shell");
        assert_eq!(AskKind::Ui.wire(), "ui");
        assert_eq!(AskKind::Extension.wire(), "extension");
        assert_eq!(AskKind::Media.wire(), "media");
    }
}
