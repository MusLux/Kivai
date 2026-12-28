//! 工具注册表：**唯一**一份「有哪些工具」的名单。
//!
//! ## 为什么是 `static` 而不是运行时构造的 `Vec`
//!
//! 因为工具是**无状态**的：每个工具自己要的东西（工作目录、取消信号）都由
//! [`ToolCtx`](super::tools::ToolCtx) 在执行时传进去，结构体本身是个空壳。
//! 既然没有状态，就没有理由在运行时构造一遍——`static` 让「有哪些工具」
//! 成为编译期就定死的事实，也让 [`find`] 不需要锁。
//!
//! ## 为什么这份名单只能是**一处**
//!
//! 工具的**声明**（给模型的 schema）和它的**执行**必须在同一个地方对得上。
//! 分开登记的话，症状是「模型永远不知道有这个工具」或者「模型调了一个查不到的
//! 名字」，而代码怎么看都正常。所以这里只有一张表，schema 从同一张表上的
//! 同一个对象上取（`Tool::spec`），加工具只需要动这一行。

use super::extension::manifest::Capability;
use super::skills::SkillIndexEntry;
use super::tools::{
    Tool, browser, command_tasks, fs_edit, fs_grep, fs_list, fs_read, fs_search,
    fs_write, image, launcher, opener, output, page, run_command, shell,
    ui::{act, controls, wait, windows},
};
use crate::domain::ToolSpec;
use crate::permission::PermissionMode;
use crate::tools::catalog::{ActivationState, ToolCatalog, ToolGroup, MAX_ACTIVE_GROUPS};
use crate::tools::ToolBox;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// 本版的工具名单：五个只读文件工具（列目录 / 读文件 / 按文件名搜 / 按内容搜 /
/// 读图片）+ 一个写文件的 + 一个精确替换的 +
/// 一个启动应用的 + 一个打开文件/链接的 +
/// 一个跑 argv 命令的 + 一个后台命令任务（取输出/停止）的 +
/// 一个终端兜底（Git Bash 或 PowerShell）的 + 一个登记产出的 +
/// 四个操作 Windows 界面的 + 一个截图工具 + 一个识字工具 + 一个读浏览器页面的 +
/// 一个驱动浏览器的。
///
/// 加工具时**只改这一行**——`specs()` 和 `find()` 都是从它推出来的。
static TOOLS: &[&dyn Tool] = &[
    &fs_list::ListDir,
    &fs_read::ReadFile,
    &fs_search::SearchFiles,
    &fs_grep::Grep,
    &fs_write::WriteFile,
    &fs_edit::EditFile,
    &launcher::LaunchApp,
    &opener::Open,
    &output::Output,
    &run_command::RunCommand,
    &command_tasks::CommandTask,
    &shell::Shell,
    &windows::Windows,
    &controls::Controls,
    &wait::Wait,
    &act::Act,
    &image::Screenshot,
    &image::ReadImage,
    // 识别图片里的文字（文字识别，出文本不出图）。只读、不弹确认；没有可用
    // 识别提供方时它会说清去哪个设置项开启。
    &image::OcrImage,
    // 读用户浏览器**当前活动标签**的文字。只读、不驱动；`ctx.page` 只在用户
    // 这一轮明确要求看浏览器/网页时才给（见 `deep::tools::page`）。
    &page::ReadPage,
    // 驱动浏览器工具（地址、前进/后退/刷新、标签页）。`required_mode` 是
    // 完全权限——默认/仅可查看下它**不在**工具表里，模型看不到也调不到。
    &browser::Browser,
];

/// 没有工作目录时唯一还挂着的本机工具：按引用读用户附件（`kivai_read_file`）。
///
/// 它不是本地工具（`is_local() == false`，读的是库里的附件正文，不碰磁盘），
/// 所以不受工作目录门禁管。单独一张表而不是塞进 [`TOOLS`]，是为了让
/// 「有工作目录」和「没有工作目录」两种轮次拿到**同名但不同 schema** 的工具：
/// 有目录时是 [`fs_read::ReadFile`]（能读 path/paths），没有时是
/// [`fs_read::ReadAttachment`]（只有 attachment）。两张表同时进同一个
/// `ToolSet` 会撞名，所以 [`ToolSet::local_visible`] 只按轮次二选一。
static ATTACHMENT_READ: &[&dyn Tool] = &[&fs_read::ReadAttachment];

/// 全部工具。给 agent 循环拼工具声明用。
pub fn all() -> &'static [&'static dyn Tool] {
    TOOLS
}

/// 按名字找一个工具。
///
/// 找不到是 `None` 而不是报错：**模型可以编出一个不存在的工具名**，那是它的
/// 常见错误之一，agent 循环要把它变成一条正常的工具结果回灌（「没有这个工具，
/// 现有的是这些……」），而不是终结整轮。
pub fn find(name: &str) -> Option<&'static dyn Tool> {
    TOOLS.iter().copied().find(|t| t.name() == name)
}

/// 拼成给模型看的声明列表。
///
/// 生产路径按扩展/开关现拼（见 `agent`、`gate`），这里只给注册表的一致性
/// 断言用：`specs()` 和 `all()` 必须始终一一对应。
#[cfg(test)]
pub fn specs() -> Vec<ToolSpec> {
    // 从 `all()` 推，而不是直接用 `TOOLS`：两者必须永远一致（`specs().len() ==
    // all().len()` 是注册表测试里的一条断言），走同一条路就不会有一天只改了一处。
    all().iter().map(|t| t.spec()).collect()
}

/// 现有工具的名字，用来在「模型编了个工具名」时告诉它有哪些。
pub fn names() -> Vec<&'static str> {
    TOOLS.iter().map(|t| t.name()).collect()
}

/// 一个原生工具需要哪项扩展能力。`None` 表示不能从扩展里转发。
///
/// 这是「扩展申请了什么能力」和「原生工具实际能做什么」之间的**唯一**一份映射：
/// 清单校验、能力推断、运行期再核都从这里取。新增工具如果漏了映射，
/// 下面的单测会失败，而不是等到用户装上扩展才发现转发不了。
pub fn native_capability(tool: &str) -> Option<Capability> {
    use Capability::*;
    Some(match tool {
        "kivai_list_dir"
        | "kivai_read_file"
        | "kivai_search_files"
        | "kivai_grep"
        | "kivai_read_image" => FsRead,
        "kivai_write_file" | "kivai_edit_file" => FsWrite,
        "kivai_run_command" | "kivai_command_task" => ProcessRun,
        "kivai_shell" => ProcessShell,
        "kivai_launch_app" => AppLaunch,
        "kivai_open" => AppOpen,
        "kivai_ui_windows" | "kivai_ui_controls" | "kivai_ui_wait" => UiInspect,
        "kivai_ui_act" => UiControl,
        "kivai_screenshot" => ScreenCapture,
        "kivai_output" => OutputWrite,
        _ => return None,
    })
}

/// 一轮对话里模型能看到的全部工具：本地工具、扩展动作、联网工具、
/// 这一轮连上的 MCP 工具。
///
/// ## 为什么不是直接把它们塞进 `TOOLS`
///
/// `TOOLS` 是 `&'static` 的：编译期就定死、不需要锁、也不需要谁去初始化。
/// 扩展动作和 MCP 工具的名字、数量都是**运行时**才有的（装了哪些扩展、服务器
/// 连没连上），装不进 `'static`。所以「这一轮有哪些工具」是每次轮次开始时拼出来的
/// 一个值——但**拼的地方只有这一处**，`specs()` / `find()` / `names()` 都从这里出，
/// 不会出现「声明里有、查不到」或者反过来。
///
/// ## 为什么 `local` 是个开关
///
/// 本地工具要工作目录才可用（见 `agent::run_tool`），MCP 工具不要。没有工作目录
/// 时这个值就是 `ToolSet::new(false, mcp_tools)`。把它做成一个字段而不是
/// 「空 Vec 就是没有本地工具」，是因为两者混在一起时 `is_empty` 还得分情况——
/// 而「有没有工具可用」这个判断只该有一处。
///
/// 没有工作目录的轮次里，`local` 为假时还能单独挂一个附件读取工具
/// （[`ToolSet::with_attachment_read`]）——它读的是会话里存的附件，不碰磁盘。
/// 它和本地工具共用 `kivai_read_file` 这个名字，所以两者互斥：
/// `local_visible()` 按「本地 → 附件读取 → 空」三选一。
#[derive(Clone)]
pub struct ToolSet {
    local: bool,
    /// 没有工作目录时是否挂附件读取工具。只在 `local == false` 时起作用；
    /// 与本地工具同名（`kivai_read_file`），所以真正挂哪个由 [`ToolSet::local_visible`] 决定。
    attachment_read: bool,
    /// 这一轮生效的权限档。所有 `specs/find/names/counts` 都按它过滤；
    /// 默认 `Default` 时和加权限之前完全一样。
    mode: PermissionMode,
    /// 扩展动作（`ext__<扩展id>__<动作id>`）。它们和原生本地工具一样要工作目录，
    /// 所以只在 `local == true` 的轮次里出现；插件开关和窗口状态已经在
    /// `extension::runtime::load` 里筛过一遍。
    ///
    /// **这一簇不按权限档过滤**：声明随时可读（2026-11-05），执行时由每个动作的
    /// `required_mode` 判。其他运行时工具（联网/媒体/MCP）仍然按档过滤。
    ext: Vec<Arc<dyn Tool>>,
    /// 联网工具。**和深度AI 的开关无关**：深度AI 关着的时候基础那条路走的是
    /// 预检索，根本不经过这里；深度开着的时候它们和本地工具并列挂进来。
    web: Vec<Arc<dyn Tool>>,
    /// 媒体工具（图像 / 视频生成）。和联网一样**不需要工作目录**，只在用户
    /// 配置了对应模型的那一轮出现；没有配置时这里就是空的。
    media: Vec<Arc<dyn Tool>>,
    /// 项目自带的技能说明（`kivai_skill`）。**不受 `local` 影响**：技能根目录和
    /// 清单在构造时就扫好了，执行时只在那些目录里读，不需要这一轮带着本机文件工具
    /// （见 `tools::skill` 的模块文档）。
    skills: Vec<Arc<dyn Tool>>,
    /// 技能索引：名字 + 一句短描述（索引里最多 50 字），静态拼进 system prompt。
    ///
    /// 它和 `skills` 是两件事：`skills` 是工具（`kivai_skill`），索引是**内容目录**。
    /// 工具永远常驻；索引只负责让模型知道「有哪些资料」，不参与权限或加载判断。
    skill_index: Vec<SkillIndexEntry>,
    /// 这一轮索引是否跳过了项目自带的 `.agents/skills`（项目开关打开、而且确实
    /// 有这类技能）。提示词靠它在清单非空时补一句兜底，免得模型以为项目没技能。
    skill_project_hidden: bool,
    mcp: Vec<Arc<dyn Tool>>,
    /// 按需加载的元工具（`kivai_load`）。只有启用按需加载时才挂。
    meta: Vec<Arc<dyn Tool>>,
    /// 长期记忆检索（`kivai_memory_search`）。深度AI 开着、并且不是后台续聊时
    /// 才挂；它不依赖工作目录，所以计入 [`ToolSet::external_count`]。
    ///
    /// **不能塞进 `meta`**：`is_empty` 数 meta、`external_count` 不数 meta，
    /// 混在一起会让无工作目录时的提示词说「你没有任何工具」而请求里其实发了一个。
    ///
    /// 2026-12-05 起它属于按需组 `memory`，不再常驻；`meta` 只放加载入口和
    /// 取回旧结果的元工具。
    memory: Vec<Arc<dyn Tool>>,
    /// 扩展文档（`kivai_extension_doc`）。深度AI 开着、并且这一轮有工具时
    /// 才挂；不依赖工作目录，属于按需组 `extension`。
    ///
    /// 单独一个槽位而不是塞进 `meta`：`meta` 永远常驻，放进去就没法按需加载；
    /// 也不能塞进 `memory`——两者的能力和提示词分支是分开的。
    docs: Vec<Arc<dyn Tool>>,
    /// 子 Agent 的编排工具（`list_subagents` / `spawn_subagent`）。只有「深度AI
    /// 开着 + 会话在在建项目里 + 项目有启用的定义」时才挂；它们和联网一样不需要
    /// 工作目录，权限仍按 `required_mode` 过滤。
    supervisor: Vec<Arc<dyn Tool>>,
    /// 计划工具（`kivai_plan`）。只有深度AI 的**父轮次**才挂：子 Agent 用
    /// `restricted_to` 收窄时会被清掉，因为执行一步的人不该改计划。
    plan: Vec<Arc<dyn Tool>>,
    /// 外部任务中转工具（`kivai_relay_*`）。和 `plan` 同一档：只有深度AI 的
    /// 父轮次、并且中转插件开着时才挂；子 Agent 收窄时清掉。
    relay: Vec<Arc<dyn Tool>>,
    /// 会话级加载状态。`None` = 不做按需加载，所有 eligible 工具常驻。
    activation: Option<Arc<ActivationState>>,
    /// 白名单。`None` = 不过滤；`Some` 时所有读取（声明、查表、计数）只看这些名字。
    ///
    /// 子 Agent 用它把「这一轮给主对话的全部工具」收窄成「定义里允许的那几个」。
    /// 放在 `ToolSet` 而不是在子 Agent 那边另造一份，是为了让**声明、查表、提示词**
    /// 仍然从同一个对象出——分开算迟早会有一处忘了过滤。
    allow: Option<Arc<BTreeSet<String>>>,
}

impl ToolSet {
    /// 只有本地工具（**测试**里当 `static` 用）。`const` 是为了能当 `static`。
    ///
    /// 生产路径上是 `ToolSet::new(access.tools_sent(), mcp_tools)`
    /// 再按需 `.with_web(...)`——本地有没有工具由门禁说了算，不由这个便捷函数说了算。
    #[cfg(test)]
    pub const fn local_only() -> Self {
        Self {
            local: true,
            attachment_read: false,
            mode: PermissionMode::Default,
            ext: Vec::new(),
            web: Vec::new(),
            media: Vec::new(),
            skills: Vec::new(),
            skill_index: Vec::new(),
            skill_project_hidden: false,
            mcp: Vec::new(),
            meta: Vec::new(),
            memory: Vec::new(),
            docs: Vec::new(),
            supervisor: Vec::new(),
            plan: Vec::new(),
            relay: Vec::new(),
            activation: None,
            allow: None,
        }
    }

    pub fn new(local: bool, mcp: Vec<Arc<dyn Tool>>) -> Self {
        Self {
            local,
            attachment_read: false,
            mode: PermissionMode::Default,
            ext: Vec::new(),
            web: Vec::new(),
            media: Vec::new(),
            skills: Vec::new(),
            skill_index: Vec::new(),
            skill_project_hidden: false,
            mcp,
            meta: Vec::new(),
            memory: Vec::new(),
            docs: Vec::new(),
            supervisor: Vec::new(),
            plan: Vec::new(),
            relay: Vec::new(),
            activation: None,
            allow: None,
        }
    }

    /// 只保留白名单里的工具。用于子 Agent：**当前轮可用 ∩ 定义 allowlist**。
    ///
    /// 白名单之外的工具在这里被一次性收窄，声明、查表、计数都跟着少——
    /// 子 Agent 看不到，也不可能调到。`activation` 不继承：子 Agent 没有
    /// `kivai_load`（它在禁止项里），不需要开组状态，也省得两个会话互相影响。
    pub fn restricted_to(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.allow = Some(Arc::new(names.into_iter().collect()));
        self.activation = None;
        self.meta.clear();
        // 子 Agent 故意不读深度记忆：它这一轮的输入是父对话派下来的任务，
        // 不该自己翻用户的长期记忆。
        self.memory.clear();
        // 扩展文档由父对话按需读；子 Agent 写扩展不在允许范围里。
        self.docs.clear();
        // 子 Agent 是执行者，不是拆任务的人：计划工具不递下去；外部派活也只
        // 属于主对话。
        self.plan.clear();
        self.relay.clear();
        // 子 Agent 的任务正文是父对话派下来的，看不到父会话的附件引用，
        // 单独挂一个读附件的工具只会让模型去试一个拿不到 id 的调用。
        self.attachment_read = false;
        self
    }

    fn is_allowed(&self, name: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|set| set.contains(name))
    }

    fn visible_tools<'a>(
        &'a self,
        tools: &'a [Arc<dyn Tool>],
    ) -> impl Iterator<Item = &'a dyn Tool> + 'a {
        visible(tools, self.mode).filter(move |t| self.is_allowed(t.name()))
    }

    /// 挂上「按引用读附件」这一个工具（没有工作目录的深度AI 轮次用）。
    ///
    /// 它读的是会话里存的附件正文，不碰磁盘，所以不受工作目录门禁管——见
    /// [`fs_read::ReadAttachment`]。`local` 为真时这个标记不起作用：
    /// 有工作目录就用完整的 `ReadFile`，不需要也不该再挂一个同名的瘦版本。
    pub fn with_attachment_read(mut self) -> Self {
        if !self.local {
            self.attachment_read = true;
        }
        self
    }

    /// 这一轮是不是挂着「按引用读附件」那个工具（而不是完整的本地读取）。
    /// 提示词靠它说明「本机文件工具用不了，但附件还能读」。
    pub fn has_attachment_read(&self) -> bool {
        !self.local && self.attachment_read
    }

    /// 设置这一轮的权限档。读取时过滤，所以调用顺序不影响结果。
    pub fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self
    }

    /// 把这一轮加载出来的扩展动作挂上。单独一个方法，理由和 [`ToolSet::with_web`]
    /// 一样：`new` 的测试调用点很多，扩展只有生产路径会加。
    pub fn with_ext(mut self, ext: Vec<Arc<dyn Tool>>) -> Self {
        self.ext = ext;
        self
    }

    /// 把联网工具挂上。单独一个方法而不是加一个构造参数：`new` 有一堆测试调用点，
    /// 而联网只有生产路径会加——参数一多，测试里那些 `false, vec![], vec![]`
    /// 就会变成「这个到底该传什么」的又一道题。
    pub fn with_web(mut self, web: Vec<Arc<dyn Tool>>) -> Self {
        self.web = web;
        self
    }

    /// 把这一轮配置好的媒体工具挂上。和 [`ToolSet::with_web`] 同一个理由：
    /// 只有生产路径会加，`new` 的测试调用点不需要多一个参数。
    pub fn with_media(mut self, media: Vec<Arc<dyn Tool>>) -> Self {
        self.media = media;
        self
    }

    /// 把项目里扫出来的技能工具挂上。和 [`ToolSet::with_web`] 同一个理由：
    /// 只有生产路径会加；没有技能时这里是空的，模型也看不到 `kivai_skill`。
    pub fn with_skills(mut self, skills: Vec<Arc<dyn Tool>>) -> Self {
        self.skills = skills;
        self
    }

    /// 挂上技能索引。和 `with_skills` 一起用：工具负责读，索引负责让模型知道有什么。
    pub fn with_skill_index(mut self, index: Vec<SkillIndexEntry>) -> Self {
        self.skill_index = index;
        self
    }

    /// 提示词索引。空 = 没有技能，或者工具没挂上。
    pub fn skill_index(&self) -> &[SkillIndexEntry] {
        &self.skill_index
    }

    /// 这一轮索引跳过了项目自带的 `.agents/skills`（而且确实有这类技能）。
    /// 只用于提示词兜底，不参与工具可见性或权限判断。
    pub fn with_skill_project_hidden(mut self, hidden: bool) -> Self {
        self.skill_project_hidden = hidden;
        self
    }

    /// 见 [`ToolSet::with_skill_project_hidden`]。
    pub fn skill_project_hidden(&self) -> bool {
        self.skill_project_hidden
    }

    /// 挂上按需加载的元工具（`kivai_load`）。只有启用按需加载时才调用。
    pub fn with_meta(mut self, meta: Vec<Arc<dyn Tool>>) -> Self {
        self.meta = meta;
        self
    }

    /// 挂上长期记忆检索。和 [`ToolSet::with_web`] 同一个理由：只有生产路径会加，
    /// `new` 的测试调用点不影响。
    pub fn with_memory(mut self, memory: Vec<Arc<dyn Tool>>) -> Self {
        self.memory = memory;
        self
    }

    /// 挂上扩展文档。和 [`ToolSet::with_memory`] 同一档：只有生产路径会加。
    pub fn with_docs(mut self, docs: Vec<Arc<dyn Tool>>) -> Self {
        self.docs = docs;
        self
    }

    /// 挂上子 Agent 的编排工具。和 [`ToolSet::with_web`] 同一个理由：`new` 的测试
    /// 调用点很多，而这两件工具只有项目会话才挂。
    pub fn with_supervisor(mut self, supervisor: Vec<Arc<dyn Tool>>) -> Self {
        self.supervisor = supervisor;
        self
    }

    /// 挂上计划工具。只有深度AI 的父轮次调用；子 Agent 那边会被
    /// [`ToolSet::restricted_to`] 清掉。
    pub fn with_plan(mut self, plan: Vec<Arc<dyn Tool>>) -> Self {
        self.plan = plan;
        self
    }

    /// 挂上外部任务中转工具。只有深度AI 的父轮次、并且中转插件开着时调用。
    pub fn with_relay(mut self, relay: Vec<Arc<dyn Tool>>) -> Self {
        self.relay = relay;
        self
    }

    /// 启用会话级按需加载。传 `None` 或根本不调用，就是“全部常驻”。
    pub fn with_activation(mut self, activation: Arc<ActivationState>) -> Self {
        self.activation = Some(activation);
        self
    }

    /// 这一轮是否真的在按需加载。`Some` 但档位是 `Off` 时不算。
    pub fn deferred(&self) -> bool {
        self.activation.as_ref().is_some_and(|a| a.deferred())
    }

    /// 把会话里已经不再 eligible 的组剔掉。权限档、工作目录、扩展开关变化后调用。
    pub fn retain_active(&self) {
        let Some(activation) = &self.activation else {
            return;
        };
        let allowed: BTreeSet<String> = self.groups().into_iter().map(|g| g.id).collect();
        activation.retain(&allowed);
    }

    /// 一个工具现在该不该进请求。core 和元工具永远进。
    fn tool_loaded(&self, tool: &dyn Tool) -> bool {
        match (&self.activation, tool.group()) {
            (Some(activation), Some(group)) if activation.deferred() => {
                activation.contains(group)
            }
            _ => true,
        }
    }

    /// 一个工具是否属于已加载的组。`run_tool` 用它拦“未加载就调用”。
    fn tool_is_active(&self, tool: &dyn Tool) -> bool {
        self.tool_loaded(tool)
    }

    /// 这一轮模型一个工具都看不到。`prompt` 和 `reply_note` 都拿它判断要不要
    /// 说「这次没有工具」——所以它必须算上**每一个槽位**（本地、扩展、联网、媒体、
    /// MCP、记忆、文档、技能、编排、计划、中转），而且算的是**过滤之后**的可见集合。
    pub fn is_empty(&self) -> bool {
        let local_visible = self.local_visible().next().is_some();
        !local_visible
            && !self.meta.iter().any(|t| self.is_allowed(t.name()))
            && self.memory_count() == 0
            && self.docs_count() == 0
            && self.ext_count() == 0
            && self.web_count() == 0
            && self.media_count() == 0
            && self.skill_count() == 0
            && self.supervisor_count() == 0
            && self.plan_count() == 0
            && self.relay_count() == 0
            && self.mcp_count() == 0
    }

    /// 这一轮有几个扩展动作。提示词/回复说明靠它决定要不要提扩展。
    ///
    /// **不按权限档过滤**（2026-11-05 用户定的）：扩展动作的声明属于「任何时候
    /// 都能读」的那一半，仅可查看下也要让模型知道有哪些动作。能不能执行由
    /// [`Tool::required_mode`] 在 `agent::run_tool` 里另判——`find` 查得到，
    /// 但不够档时会得到一条明确的权限拒绝，而不是「没有这个工具」。
    pub fn ext_count(&self) -> usize {
        self.ext
            .iter()
            .filter(|t| self.is_allowed(t.name()))
            .count()
    }

    /// 这一轮接上了几个 MCP 工具。提示词靠它决定说不说 MCP 那一段。
    pub fn mcp_count(&self) -> usize {
        self.visible_tools(&self.mcp).count()
    }

    /// 这一轮挂了几个长期记忆检索工具。提示词和 `external_count` 都用它。
    pub fn memory_count(&self) -> usize {
        self.visible_tools(&self.memory).count()
    }

    /// 这一轮挂了几个扩展文档工具。
    pub fn docs_count(&self) -> usize {
        self.visible_tools(&self.docs).count()
    }

    /// 这一轮有几个联网工具。提示词靠它决定说不说联网那一段。
    pub fn web_count(&self) -> usize {
        self.visible_tools(&self.web).count()
    }

    /// 这一轮有几个媒体工具。提示词靠它决定说不说「你能生成图片/视频」——
    /// 只配了图像模型时视频工具根本不存在，措辞不能写死两个都在。
    pub fn media_count(&self) -> usize {
        self.visible_tools(&self.media).count()
    }

    /// 这一轮挂了几个技能这一组的工具（读技能 + 写草稿）。
    ///
    /// `is_empty` / `external_count` 用它回答「还有没有别的工具」；提示词里
    /// 「技能说明也能查看」那一句**不能**用它——写草稿的工具不算能读技能，
    /// 见 [`ToolSet::has_skill_tool`]。
    pub fn skill_count(&self) -> usize {
        self.visible_tools(&self.skills).count()
    }

    /// 这一轮有没有 `kivai_skill`（**读**技能）这个工具。
    ///
    /// 提示词靠它决定说不说「项目和全局的技能说明也能查看」。不能按
    /// [`ToolSet::skill_count`] 判：`skills` 里还挂着写草稿的 `kivai_skill_draft`，
    /// 一条技能都没有时它照样在，按数量判会让提示词谎称「能读技能」。
    pub fn has_skill_tool(&self) -> bool {
        self.visible_tools(&self.skills)
            .any(|tool| tool.name() == "kivai_skill")
    }

    /// 这一轮挂没挂子 Agent 的编排工具。提示词靠它决定说不说子 Agent 那一段。
    pub fn supervisor_count(&self) -> usize {
        self.visible_tools(&self.supervisor).count()
    }

    /// 这一轮挂没挂 `kivai_plan`。提示词靠它决定说不说规划协议。
    pub fn plan_count(&self) -> usize {
        self.visible_tools(&self.plan).count()
    }

    /// 这一轮挂没挂 `kivai_relay_*`。提示词靠它决定说不说外部派活那一段。
    pub fn relay_count(&self) -> usize {
        self.visible_tools(&self.relay).count()
    }

    /// 「工作目录之外」的工具加在一起（联网、MCP、扩展动作、技能说明、
    /// 长期记忆检索、扩展文档）。
    /// 没有工作目录时，门禁提示靠它决定说「我手里还有别的工具」还是「我手里什么都没有」。
    ///
    /// 联网和 MCP 算进来是因为它们**不归工作目录管**：没有工作目录时照样能用。
    /// 扩展动作也算：扩展本身不需要工作目录（不碰文件的那部分动作照常能跑），
    /// 说「我手里没有工具」同样是假话；其中读写文件/跑程序的会被工具层拒，
    /// 提示词另有一段说明。
    ///
    /// **附件读取不算**：它不是槽位工具，而是「本地工具」那个位置在没有工作目录时的
    /// 替代品；有没有它由 [`ToolSet::has_attachment_read`] 单独回答。
    pub fn external_count(&self) -> usize {
        self.web_count()
            + self.media_count()
            + self.mcp_count()
            + self.ext_count()
            + self.skill_count()
            + self.supervisor_count()
            + self.relay_count()
            + self.memory_count()
            + self.docs_count()
    }

    /// 这一轮可以加载的组。只有真正启用按需加载时才有内容。
    ///
    /// 组只收 eligible 的工具：权限档、插件开关、窗口状态都已经在各自的
    /// 集合里过滤过。core（`group() == None`）不进索引，它一直常驻。
    pub fn groups(&self) -> Vec<ToolGroup> {
        if !self.deferred() {
            return Vec::new();
        }
        let mut map: BTreeMap<String, ToolGroup> = BTreeMap::new();
        for tool in self.local_visible() {
            push_group(&mut map, tool);
        }
        for tool in self
            .ext
            .iter()
            .filter(|t| self.is_allowed(t.name()))
        {
            push_group(&mut map, tool.as_ref());
        }
        for tool in self.visible_tools(&self.skills) {
            push_group(&mut map, tool);
        }
        // 能力型工具（记忆 / 扩展文档 / 计划 / 外部任务）和本地工具走同一条
        // 分组路径：它们的槽位不同，但「组」只决定 schema 什么时候进请求。
        for tool in self.visible_tools(&self.docs) {
            push_group(&mut map, tool);
        }
        for tool in self.visible_tools(&self.memory) {
            push_group(&mut map, tool);
        }
        for tool in self.visible_tools(&self.plan) {
            push_group(&mut map, tool);
        }
        for tool in self.visible_tools(&self.relay) {
            push_group(&mut map, tool);
        }
        for tool in self.visible_tools(&self.web) {
            push_group(&mut map, tool);
        }
        for tool in self.visible_tools(&self.media) {
            push_group(&mut map, tool);
        }
        for tool in self.visible_tools(&self.mcp) {
            push_group(&mut map, tool);
        }
        let mut groups: Vec<ToolGroup> = map.into_values().collect();
        groups.sort_by(|a, b| {
            group_rank(&a.id)
                .cmp(&group_rank(&b.id))
                .then_with(|| a.id.cmp(&b.id))
        });
        groups
    }

    /// 已加载的组 id，排好序。
    pub fn active_groups(&self) -> Vec<String> {
        self.activation
            .as_ref()
            .map(|a| a.active().into_iter().collect())
            .unwrap_or_default()
    }

    /// 加载一组工具。校验全部合法才原子写入；不合法时一个都不加。
    pub fn activate(&self, groups: &[String]) -> Result<Vec<String>, String> {
        let Some(activation) = &self.activation else {
            return Err("这一轮没有启用按需加载。".to_string());
        };
        let allowed: BTreeSet<String> = self.groups().into_iter().map(|g| g.id).collect();
        activation.activate(groups, &allowed, MAX_ACTIVE_GROUPS)
    }

    /// 把历史/回放里真正用过的工具组重新装回来。
    ///
    /// 按需加载状态只活在内存里：重启、换档或压缩清掉之后，上一段对话里用过的
    /// 组会从请求里消失。模型还能凭历史直接调用并自动装组，但那会在轮内改一次
    /// 工具数组和系统头，把上一轮末尾的前缀缓存断成两半。回合拼装时先按历史把
    /// 组装回去，重启后的第一发就恢复成上次的工具表。
    ///
    /// 只认当前 [`ToolSet::groups`] 里的组：历史里已经不再 eligible 的工具
    /// （权限收窄、插件关了、工作目录没了）不会把组拉回来。组数到顶时按 id
    /// 顺序装到上限为止，不报错——恢复历史只是尽量保持前缀稳定，不该拦住这一轮。
    pub fn restore_history_groups(&self, tool_names: &[&str]) -> Vec<String> {
        if !self.deferred() {
            return Vec::new();
        }
        let mut by_tool: BTreeMap<String, String> = BTreeMap::new();
        for group in self.groups() {
            let id = group.id;
            for name in group.tools {
                by_tool.insert(name, id.clone());
            }
        }
        let active: BTreeSet<String> = self.active_groups().into_iter().collect();
        let mut wanted: BTreeSet<String> = BTreeSet::new();
        for name in tool_names {
            if let Some(id) = by_tool.get(*name)
                && !active.contains(id)
            {
                wanted.insert(id.clone());
            }
        }
        if wanted.is_empty() {
            return Vec::new();
        }
        let room = MAX_ACTIVE_GROUPS.saturating_sub(active.len());
        let selected: Vec<String> = wanted.into_iter().take(room).collect();
        if selected.is_empty() {
            return Vec::new();
        }
        self.activate(&selected).unwrap_or_default()
    }

    /// 以 `prefix` 开头的组里有没有已经加载的（`ext:` / `mcp:` 用）。没启用按需
    /// 加载时恒为 `true`——那时所有 eligible 工具都常驻。
    pub fn has_loaded_prefix(&self, prefix: &str) -> bool {
        if !self.deferred() {
            return true;
        }
        self.active_groups().iter().any(|g| g.starts_with(prefix))
    }

    /// 这个名字背后的工具现在能不能直接调用。没启用按需加载时恒为 `true`。
    pub fn is_active(&self, name: &str) -> bool {
        self.find(name)
            .map(|t| self.tool_is_active(t))
            .unwrap_or(false)
    }

    /// 拼成给模型看的声明列表。本地在前、扩展紧跟（它们也是本地能力）、联网其次
    /// （它和「查资料」最贴近，而模型对前面几行更敏感）、MCP 在后。
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut out = Vec::new();
        out.extend(
            self.local_visible()
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        // 元工具永远在；它自己就是加载入口。白名单仍然适用（子 Agent 没有加载入口）。
        out.extend(
            self.meta
                .iter()
                .filter(|t| self.is_allowed(t.name()))
                .map(|t| t.spec()),
        );
        // 长期记忆检索、扩展文档：按需组里的只读工具，权限档仍然是全档可见。
        out.extend(
            self.visible_tools(&self.memory)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.docs)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        // 扩展动作不按档过滤：声明随时可读，执行时再看 `required_mode`。
        out.extend(
            self.ext
                .iter()
                .filter(|t| self.is_allowed(t.name()))
                .filter(|t| self.tool_loaded(t.as_ref()))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.skills)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.web)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.media)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.supervisor)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.plan)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.relay)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out.extend(
            self.visible_tools(&self.mcp)
                .filter(|t| self.tool_loaded(*t))
                .map(|t| t.spec()),
        );
        out
    }

    /// 按名字找一个。顺序和 `specs()` 一致——本地优先，然后扩展、联网，
    /// 最后 MCP。正常不会撞（本地是 `kivai_`、扩展是 `ext__`、MCP 是
    /// `mcp__`），但撞了也得有一个确定的答案
    /// （和 `wire_name` 里「重名加后缀」是同一条纪律）。
    pub fn find(&self, name: &str) -> Option<&dyn Tool> {
        if !self.is_allowed(name) {
            return None;
        }
        if let Some(t) = self.meta.iter().find(|t| t.name() == name) {
            return Some(t.as_ref());
        }
        if let Some(t) = self.visible_tools(&self.memory).find(|t| t.name() == name) {
            return Some(t);
        }
        if let Some(t) = self.visible_tools(&self.docs).find(|t| t.name() == name) {
            return Some(t);
        }
        // 本地工具和「没有工作目录时的附件读取」二选一：两者同名，宁可在这里
        // 按这一轮挂的那张表查，也不要再另写一套名字判断。
        if let Some(t) = self.local_visible().find(|t| t.name() == name) {
            return Some(t);
        }
        // 扩展动作连声明一起常驻：权限不够时**照样查得到**，由 `run_tool` 给出
        // 「需要更高权限」的拒绝。查不到的话模型会以为工具名不存在，换个名字硬试。
        if let Some(t) = self.ext.iter().find(|t| t.name() == name) {
            return Some(t.as_ref());
        }
        if let Some(t) = self.visible_tools(&self.skills).find(|t| t.name() == name) {
            return Some(t);
        }
        self.visible_tools(&self.web)
            .chain(self.visible_tools(&self.media))
            .chain(self.visible_tools(&self.supervisor))
            .chain(self.visible_tools(&self.plan))
            .chain(self.visible_tools(&self.relay))
            .chain(self.visible_tools(&self.mcp))
            .find(|t| t.name() == name)
    }

    /// 这一轮所有工具的名字（给「模型编了个名字」时的提示、以及正文里工具痕迹的
    /// 识别用）。**扩展、联网和 MCP 的名字也算**：否则模型把
    /// `ext__x__y(...)` 写进正文时，那行会被当成普通正文留在历史里。
    pub fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        out.extend(
            self.meta
                .iter()
                .filter(|t| self.is_allowed(t.name()))
                .map(|t| t.name().to_string()),
        );
        out.extend(self.visible_tools(&self.memory).map(|t| t.name().to_string()));
        out.extend(self.visible_tools(&self.docs).map(|t| t.name().to_string()));
        out.extend(self.local_visible().map(|t| t.name().to_string()));
        out.extend(
            self.ext
                .iter()
                .filter(|t| self.is_allowed(t.name()))
                .map(|t| t.name().to_string()),
        );
        out.extend(self.visible_tools(&self.skills).map(|t| t.name().to_string()));
        out.extend(self.visible_tools(&self.web).map(|t| t.name().to_string()));
        out.extend(self.visible_tools(&self.media).map(|t| t.name().to_string()));
        out.extend(
            self.visible_tools(&self.supervisor)
                .map(|t| t.name().to_string()),
        );
        out.extend(self.visible_tools(&self.plan).map(|t| t.name().to_string()));
        out.extend(self.visible_tools(&self.relay).map(|t| t.name().to_string()));
        out.extend(self.visible_tools(&self.mcp).map(|t| t.name().to_string()));
        out
    }

    /// 这一轮可见的原生工具（只读档会少掉写/命令/UI 动作那些）。
    ///
    /// 三选一：有工作目录 → 整张 [`TOOLS`]；没有工作目录但挂了附件读取 →
    /// 只有 [`ATTACHMENT_READ`]；否则空。两张表都用同一个名字 `kivai_read_file`，
    /// 所以绝不能同时可见。
    fn local_visible(&self) -> impl Iterator<Item = &'static dyn Tool> + '_ {
        let mode = self.mode;
        let table: &'static [&'static dyn Tool] = if self.local {
            all()
        } else if self.attachment_read {
            ATTACHMENT_READ
        } else {
            &[]
        };
        table
            .iter()
            .copied()
            .filter(move |t| mode.allows(t.required_mode()))
            .filter(move |t| self.is_allowed(t.name()))
    }
}

/// 按权限档过滤一组运行时工具（联网 / 媒体 / MCP）。
///
/// **扩展不在这里过**：扩展声明随时可读，执行由 `required_mode` 在
/// `agent::run_tool` 里判（见 [`ToolSet::ext_count`]）。
///
/// 读取时过滤而不是在 `with_mode` 里 `retain`：这样 `with_mode` 和
/// `with_ext/with_web` 的调用顺序不影响结果，也不会让 `with_mode` 悄悄丢掉
/// 之后才挂上来的工具。
fn visible<'a>(
    tools: &'a [Arc<dyn Tool>],
    mode: PermissionMode,
) -> impl Iterator<Item = &'a dyn Tool> + 'a {
    tools
        .iter()
        .filter(move |t| mode.allows(t.required_mode()))
        .map(|t| t.as_ref())
}

/// 把一个工具挂进它所属的组。没有组的（core）跳过。
fn push_group(map: &mut BTreeMap<String, ToolGroup>, tool: &dyn Tool) {
    let Some(id) = tool.group() else {
        return;
    };
    let label = tool.group_label().unwrap_or(id);
    let group = map.entry(id.to_string()).or_insert_with(|| ToolGroup {
        id: id.to_string(),
        label: label.to_string(),
        tools: Vec::new(),
    });
    group.tools.push(tool.name().to_string());
}

/// 索引里组的固定顺序。排序稳定，缓存才不会因为组名不同而抖。
fn group_rank(id: &str) -> u8 {
    match id {
        "ui" => 1,
        "browser" => 2,
        "media" => 3,
        "apps" => 4,
        // 能力型组按「规划 → 派活 → 查资料」的顺序排，和模型做事的顺序一致。
        "plan" => 5,
        "relay" => 6,
        "skill" => 7,
        "skill_draft" => 8,
        "extension" => 9,
        "memory" => 10,
        _ if id.starts_with("ext:") => 11,
        _ if id.starts_with("mcp:") => 12,
        _ => 13,
    }
}

impl ToolCatalog for ToolSet {
    fn groups(&self) -> Vec<ToolGroup> {
        ToolSet::groups(self)
    }

    fn active_groups(&self) -> Vec<String> {
        ToolSet::active_groups(self)
    }

    fn activate(&self, groups: &[String]) -> Result<Vec<String>, String> {
        ToolSet::activate(self, groups)
    }

    fn revision(&self) -> u64 {
        self.activation.as_ref().map(|a| a.revision()).unwrap_or(0)
    }
}

/// 中立的工具循环只认 [`ToolBox`]：它不关心这一轮是「本地 + 自定义 + MCP」
/// 还是基础联网那条路的「只有两个联网工具」。这里把上面那组固有方法原样转出去，
/// **没有第二套判据**。
impl ToolBox for ToolSet {
    fn is_empty(&self) -> bool {
        ToolSet::is_empty(self)
    }

    fn specs(&self) -> Vec<ToolSpec> {
        ToolSet::specs(self)
    }

    fn find(&self, name: &str) -> Option<&dyn Tool> {
        ToolSet::find(self, name)
    }

    fn names(&self) -> Vec<String> {
        ToolSet::names(self)
    }

    fn is_active(&self, name: &str) -> bool {
        // 这里问的是「工具名」，不是「组 id」：`ToolBox::is_active` 给执行层用。
        ToolSet::is_active(self, name)
    }

    fn catalog(&self) -> Option<&dyn ToolCatalog> {
        if self.deferred() {
            Some(self)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::tools::ui::limits as ui_limits;
    use crate::deep::tools::{ConfirmationPolicy, Risk, limits};
    use crate::tools::ToolScope;
    use crate::tools::catalog::ToolLoading;
    use std::collections::HashSet;

    /// 按需加载只撤声明，不撤注册表：没加载的组里的工具仍然 `find` 得到，
    /// 执行层会自动装组再执行；core 一直常驻。
    #[test]
    fn deferring_removes_declarations_but_keeps_core_and_lookup() {
        let activation = Arc::new(ActivationState::new());
        activation.prepare(ToolLoading::On, false);
        let set = ToolSet::local_only().with_activation(activation);

        assert!(set.deferred());
        // 终端是 core：不用加载，一直在请求里。
        assert!(set.is_active("kivai_shell"), "终端是 core，永远常驻");
        // 组里的工具没加载：查得到，但进不了这一轮的请求。
        assert!(set.find("kivai_ui_act").is_some(), "未加载也要查得到");
        assert!(!set.is_active("kivai_ui_act"));
        assert!(set.is_active("kivai_read_file"), "core 永远常驻");

        let specs = set.specs();
        assert!(specs.iter().any(|s| s.name == "kivai_shell"));
        assert!(!specs.iter().any(|s| s.name == "kivai_ui_act"));
        assert!(specs.iter().any(|s| s.name == "kivai_read_file"));

        let groups = set.groups();
        let ids: Vec<&str> = groups.iter().map(|g| g.id.as_str()).collect();
        assert!(
            !ids.contains(&"shell"),
            "终端已是 core，不该再有 shell 组：{ids:?}"
        );
        assert!(ids.contains(&"ui"), "{ids:?}");
        assert!(ids.contains(&"media"), "{ids:?}");
        assert!(ids.contains(&"apps"), "{ids:?}");

        set.activate(&["ui".to_string()]).unwrap();
        assert!(set.is_active("kivai_ui_windows"));
        assert!(set.specs().iter().any(|s| s.name == "kivai_ui_windows"));
        // 终端不因为加载别的组而变化，仍在请求里。
        assert!(set.specs().iter().any(|s| s.name == "kivai_shell"));
    }

    /// 历史里用过的组在重启/清空后能按工具名装回来；core、未知名字和当前
    /// 权限档不允许的组都不算数，重复调用也不会再动版本号。
    #[test]
    fn restore_history_groups_only_brings_back_eligible_used_groups() {
        let activation = Arc::new(ActivationState::new());
        activation.prepare(ToolLoading::On, false);
        let set = ToolSet::local_only().with_activation(activation.clone());
        assert!(set.deferred());

        let loaded = set.restore_history_groups(&[
            "kivai_ui_act",
            "kivai_list_dir",
            "kivai_browser",
            "kivai_not_a_tool",
        ]);
        assert_eq!(loaded, vec!["ui".to_string()]);
        assert!(set.is_active("kivai_ui_act"));
        assert!(set.specs().iter().any(|s| s.name == "kivai_ui_act"));
        assert!(!set.is_active("kivai_browser"));
        let after = activation.revision();

        assert!(set.restore_history_groups(&["kivai_ui_act"]).is_empty());
        assert_eq!(activation.revision(), after);
        assert!(set.restore_history_groups(&[]).is_empty());
    }

    #[test]
    fn an_unknown_group_is_refused_atomically() {
        let activation = Arc::new(ActivationState::new());
        activation.prepare(ToolLoading::On, false);
        let set = ToolSet::local_only().with_activation(activation);
        assert!(set.activate(&["ui".to_string(), "nope".to_string()]).is_err());
        assert!(!set.is_active("kivai_ui_windows"), "一次失败不许加半个组");
    }

    /// 名字不能重复。重名的话 `find` 只会返回先遇到的那个，另一个工具就永远
    /// 调不到了——而它的 schema 还在请求里，模型会以为它能用。
    #[test]
    fn names_are_unique() {
        let names = names();
        let uniq: HashSet<_> = names.iter().collect();
        assert_eq!(names.len(), uniq.len(), "工具重名：{names:?}");
    }

    /// 名字统一带前缀，免得和模型自带的工具（或者服务商后来加的内置工具）撞名。
    #[test]
    fn every_name_is_prefixed() {
        for n in names() {
            assert!(n.starts_with("kivai_"), "工具名要带 kivai_ 前缀：{n}");
        }
    }

    /// 每个工具的声明都要**完整**：说明不能空（模型靠它决定什么时候用）、
    /// 参数 schema 必须是个 object（两家服务商都按 JSON Schema 校验，
    /// 写成别的形状会被拒或者被忽略）。
    #[test]
    fn every_spec_is_complete() {
        for t in all() {
            let spec = t.spec();
            assert_eq!(spec.name, t.name());
            assert!(
                spec.description.len() > 20,
                "{} 的说明太短了，模型看不出什么时候该用它",
                spec.name
            );
            assert_eq!(
                spec.parameters["type"], "object",
                "{} 的参数 schema 必须是 object",
                spec.name
            );
        }
    }

    /// 动文件的工具，说明里必须点明范围，否则模型会一遍遍试外面的路径，
    /// 每次都被拒、每次都浪费一轮。
    ///
    /// 写和改（`kivai_write_file` / `kivai_edit_file`）还得多说一句**加宽之后的**
    /// 范围（MCP 工具源码目录、mcp.json）：它们会动用户的东西，范围说不清的
    /// 代价比读这边大得多。
    #[test]
    fn file_tools_say_which_places_they_may_touch() {
        for name in [
            "kivai_list_dir",
            "kivai_read_file",
            "kivai_search_files",
            "kivai_grep",
            "kivai_write_file",
            "kivai_edit_file",
        ] {
            let t = find(name).unwrap_or_else(|| panic!("{name} 不在注册表里"));
            assert!(
                t.description().contains("工作目录"),
                "{name} 的说明没说清范围：{}",
                t.description()
            );
        }

        // 写 / 改两条必须共用同一句范围，且这句话不能漏掉加宽后的位置
        // （MCP 源码目录、mcp.json 本身）和全局扩展目录——判据本来就只有一份。
        let shared = "范围：默认权限是工作目录、全局扩展目录、MCP 工具源码目录和 mcp.json 本身，其它地方会被拒；完全权限任意位置。";
        for name in ["kivai_write_file", "kivai_edit_file"] {
            let d = find(name).unwrap().description();
            assert!(
                d.contains(shared),
                "{name} 的说明没写清加宽后的范围：{d}"
            );
        }
    }

    /// **确认范围由用户定，不由风险等级推。**
    ///
    /// 2026-10-17 之前这里钉的是「非只读 ⇒ 必须确认」。用户那天把「打开成品应用」
    /// 整类放行了，于是 `kivai_launch_app` 成了 `Execute` 却不问。现在钉的是**放行
    /// 名单本身**：只读三件、打开文件、启动应用、列窗口/列控件/等待不问；写文件、
    /// 跑命令、终端、操作界面默认要问。
    ///
    /// 注意 `needs_confirmation()` 只是**默认**：`kivai_write_file` 新建时由 `gate`
    /// 直接放行，`kivai_ui_act` 的 `focus_window` 也是；其余动作可以按「本轮都允许…」
    /// 放行。所以这张表管的是「会不会走到确认这一步」，不是「每一次都一定弹框」。
    /// 改这张名单或某个工具的 `gate` 就是改用户的授权范围，必须有人显式回来改。
    #[test]
    fn confirmation_matches_the_auto_pass_list() {
        for t in all() {
            let auto = matches!(
                t.name(),
                "kivai_list_dir"
                    | "kivai_read_file"
                    | "kivai_search_files"
                    | "kivai_grep"
                    | "kivai_open"
                    | "kivai_output"
                    | "kivai_launch_app"
                    | "kivai_ui_windows"
                    | "kivai_ui_controls"
                    | "kivai_ui_wait"
                    // 截图和读图片文件和读文件同一档：只读、不问
                    | "kivai_screenshot"
                    | "kivai_read_image"
                    // 识别图片里的文字：和读图片同一档，只读、不问。
                    | "kivai_ocr_image"
                    // 读浏览器页面：用户明说要看才拿得到（判据在 tools::page），
                    // 拿到了就直接读，不再多问一次。
                    | "kivai_read_page"
                    // 后台命令任务（取输出/停任务）：只动模型自己起的后台任务，
                    // 不再多问一次。
                    | "kivai_command_task"
            );
            assert_eq!(
                !t.needs_confirmation(),
                auto,
                "{} 的确认行为和放行名单对不上：风险 {:?}、needs_confirmation {}",
                t.name(),
                t.risk(),
                t.needs_confirmation()
            );
        }

        // 启动应用（和后台命令任务）是「不是只读、却不问」的例外：这里单独钉住，
        // 免得哪天有人按「非只读必须问」把它改回去。
        let launch = find("kivai_launch_app").unwrap();
        assert_eq!(launch.risk(), crate::deep::tools::Risk::Execute);
        assert!(!launch.needs_confirmation());

        for name in [
            "kivai_write_file",
            "kivai_edit_file",
            "kivai_run_command",
            "kivai_shell",
            "kivai_ui_act",
        ] {
            assert!(
                find(name).unwrap().needs_confirmation(),
                "{name} 会动用户的东西，默认必须走确认（具体要不要弹由它的 gate 按参数判）"
            );
        }
        // 终端兜底**默认**要问，而且没有任何白名单；唯一的放宽是用户当场点的
        // 「本轮都允许这个目录里的终端命令」，没有持久放行。
        let shell = find("kivai_shell").unwrap();
        assert_eq!(shell.risk(), crate::deep::tools::Risk::Execute);
        assert!(shell.needs_confirmation());

        // 操作界面同理：默认要问；`focus_window` 由 gate 直接放行，其余动作
        // 可按窗口本轮放行，没有持久放行。
        let act = find("kivai_ui_act").unwrap();
        assert_eq!(act.risk(), crate::deep::tools::Risk::Execute);
        assert!(act.needs_confirmation());
    }

    #[test]
    fn find_returns_the_tool_and_unknown_names_return_none() {
        assert!(find("kivai_read_file").is_some());
        assert!(find("kivai_不存在的工具").is_none());
        // 大小写敏感：模型给的名字要么对要么错，模糊匹配会让「读」和「写」
        // 这类只差一个词的工具有一天互相顶掉。
        assert!(find("KIVAI_READ_FILE").is_none());
    }

    /// 并发只发给「纯读本机文件」的那几个。截图、列窗口、读浏览器页面虽然也是
    /// 只读，但它们碰的是共享的外部状态，同时跑会让结果互相错位。
    #[test]
    fn parallel_safe_is_limited_to_plain_file_reads() {
        for name in [
            "kivai_list_dir",
            "kivai_read_file",
            "kivai_search_files",
            "kivai_grep",
        ] {
            assert!(find(name).unwrap().parallel_safe(), "{name} 该能并行");
        }
        for name in [
            "kivai_write_file",
            "kivai_edit_file",
            "kivai_run_command",
            "kivai_command_task",
            "kivai_shell",
            "kivai_screenshot",
            "kivai_read_image",
            "kivai_ocr_image",
            "kivai_read_page",
            "kivai_ui_windows",
            "kivai_ui_controls",
            "kivai_ui_wait",
            "kivai_ui_act",
        ] {
            assert!(!find(name).unwrap().parallel_safe(), "{name} 不该并行");
        }
    }

    #[test]
    fn specs_match_the_table() {
        assert_eq!(specs().len(), all().len());
        // 加了 `kivai_write_file` 之后是 5，加了 `kivai_launch_app` 之后是 6，
        // 加了 `kivai_run_command` 之后是 7，加了 `kivai_shell` 之后是 8，
        // 加了四个 `kivai_ui_*` 之后是 12，加了 `kivai_edit_file` 之后是 13，
        // 加了 `kivai_output` 之后是 14，加了 `kivai_screenshot` /
        // `kivai_read_image` 之后是 16，加了 `kivai_read_page` 之后是 17，
        // 加了完全权限专属的 `kivai_browser` 之后是 18，加了按内容搜的
        // `kivai_grep` 之后是 19，加了批量改的 `kivai_apply_patch` 之后是 20，
        // 加了后台命令的 `kivai_command_output` / `kivai_command_stop` 之后是 22，
        // 加了按需仓库地图 `kivai_repo_map` 之后是 23，加了本机识字的
        // `kivai_ocr_image` 之后是 24；删掉仓库地图和批量补丁，把后台命令的
        // 取输出/停止合并成 `kivai_command_task` 之后是 21。
        // 这个数**故意**写死：新加工具时它会红一下，逼着回来确认「声明也跟着多了一条」，
        // 而不是悄悄多出一个模型能用、界面没显示的玩意。
        assert_eq!(specs().len(), 21);
    }

    /// 截图和读图片文件：在名单里、是只读、不弹确认框。
    ///
    /// 三条一起钉：少了第一条 `find` 找不到，少了后两条模型每次截图都会打断用户
    /// ——「看一眼」和「读一个文件」本来就是同一档授权。
    #[test]
    fn image_tools_are_registered_and_read_only() {
        for name in [
            "kivai_screenshot",
            "kivai_read_image",
            "kivai_ocr_image",
        ] {
            let tool = find(name).unwrap_or_else(|| panic!("{name} 不在注册表里"));
            assert_eq!(tool.risk(), crate::deep::tools::Risk::Read, "{name}");
            assert!(!tool.needs_confirmation(), "{name} 不该弹确认框");
            assert!(
                names().iter().any(|n| *n == name),
                "specs/names 里没有 {name}：{:?}",
                names()
            );
        }
    }

    /// 每件原生工具都要有一份完整、自洽的宿主侧元数据。
    ///
    /// Phase 0 的验收线：**不改变任何执行行为**，只把「这个工具是什么」说清楚。
    /// `spec()` 仍然只装模型需要的三样；`meta()` 不上线。
    #[test]
    fn native_tools_have_complete_contract_metadata() {
        for t in all() {
            let meta = t.meta();
            let spec = t.spec();
            let expected_scope = if t.is_local() {
                ToolScope::Workspace
            } else {
                ToolScope::Global
            };

            assert_eq!(meta.id, t.name(), "{} 的 meta.id 和 name 不一致", t.name());
            assert!(
                meta.version >= 1,
                "{} 的契约版本非法：{}",
                t.name(),
                meta.version
            );
            assert_eq!(
                meta.scope,
                expected_scope,
                "{} 的 scope 和 is_local 不一致",
                t.name()
            );
            assert_eq!(meta.risk, t.risk(), "{} 的 meta.risk 不一致", t.name());
            assert_eq!(
                meta.confirmation,
                t.confirmation(),
                "{} 的 meta.confirmation 不一致",
                t.name()
            );
            assert_eq!(
                meta.limits,
                t.limits(),
                "{} 的 meta.limits 不一致",
                t.name()
            );

            assert_eq!(spec.name, meta.id);
            assert_eq!(spec.description, t.description());
            assert_eq!(spec.parameters, t.parameters());
        }
    }

    /// 确认策略必须和现有行为对得上：`Never` ↔ 不问，`Always`/`PerCall` ↔ 要问。
    ///
    /// 额外的三条是明确的例外：
    /// - 只读一律 `Never`；
    /// - 写/执行一律不是 `Never`，除了用户 2026-10-17 明确放行的 `kivai_launch_app`；
    /// - `kivai_command_task` 也是 `Never`：action=stop 只能停**模型自己用
    ///   `background: true` 起的那个任务**，不是用户的东西，没必要为它多弹一次框。
    #[test]
    fn confirmation_policy_agrees_with_risk_and_the_auto_pass_list() {
        for t in all() {
            let policy = t.confirmation();
            assert_eq!(
                policy != ConfirmationPolicy::Never,
                t.needs_confirmation(),
                "{} 的 confirmation 和 needs_confirmation 对不上：{:?} / {}",
                t.name(),
                policy,
                t.needs_confirmation()
            );

            if t.risk() == Risk::Read {
                assert_eq!(
                    policy,
                    ConfirmationPolicy::Never,
                    "{} 是只读，却会问用户",
                    t.name()
                );
            }
            if t.risk() == Risk::Write {
                assert_ne!(
                    policy,
                    ConfirmationPolicy::Never,
                    "{} 会写盘，却标了 Never",
                    t.name()
                );
            }
            if t.risk() == Risk::Execute
                && !matches!(t.name(), "kivai_launch_app" | "kivai_command_task")
            {
                assert_ne!(
                    policy,
                    ConfirmationPolicy::Never,
                    "{} 会执行，却标了 Never",
                    t.name()
                );
            }
        }

        let launch = find("kivai_launch_app").unwrap();
        assert_eq!(launch.risk(), Risk::Execute);
        assert_eq!(launch.confirmation(), ConfirmationPolicy::Never);
    }

    /// `PerCall` 只给**有参数级旁路**的工具：写文件的新建、命令白名单、聚焦窗口。
    /// 其余要问的工具都是 `Always`——它们每次调用都进入确认流程。
    ///
    /// 策略层的「本轮都允许…」是另一回事：那是用户点过一次之后的范围授权，
    /// 不改变这里的工具级声明。
    #[test]
    fn per_call_tools_are_the_ones_with_a_gate_bypass() {
        for name in ["kivai_write_file", "kivai_run_command", "kivai_ui_act"] {
            assert_eq!(
                find(name).unwrap().confirmation(),
                ConfirmationPolicy::PerCall,
                "{name}"
            );
        }
        for name in ["kivai_edit_file", "kivai_shell"] {
            assert_eq!(
                find(name).unwrap().confirmation(),
                ConfirmationPolicy::Always,
                "{name}"
            );
        }
    }

    /// limits 至少要是正数；同时给了 timeout / max_timeout 的话，前者不能超过后者。
    /// 这里不要求每个工具都声明 limits——`None` 是合法的「没有这一项」。
    #[test]
    fn native_limits_are_positive_and_ordered() {
        for t in all() {
            let l = t.limits();
            for (label, value) in [
                ("max_input_bytes", l.max_input_bytes),
                ("max_output_bytes", l.max_output_bytes),
                ("max_items", l.max_items),
            ] {
                if let Some(n) = value {
                    assert!(n > 0, "{} 的 {label} 必须是正数", t.name());
                }
            }
            for (label, value) in [("timeout", l.timeout), ("max_timeout", l.max_timeout)] {
                if let Some(d) = value {
                    assert!(!d.is_zero(), "{} 的 {label} 不能是 0", t.name());
                }
            }
            if let (Some(timeout), Some(max)) = (l.timeout, l.max_timeout) {
                assert!(
                    timeout <= max,
                    "{} 的 timeout 大于 max_timeout",
                    t.name()
                );
            }
        }
    }

    /// 具体数值必须指回 `limits` 常量，不能在元数据里另抄一份。
    #[test]
    fn native_limits_point_at_the_shared_constants() {
        let read = find("kivai_read_file").unwrap().limits();
        assert_eq!(read.max_output_bytes, Some(limits::READ_BYTES));

        let list = find("kivai_list_dir").unwrap().limits();
        assert_eq!(list.max_items, Some(limits::LIST_ENTRIES));

        let search = find("kivai_search_files").unwrap().limits();
        assert_eq!(search.max_items, Some(limits::SEARCH_RESULTS));

        let grep = find("kivai_grep").unwrap().limits();
        assert_eq!(grep.max_items, Some(limits::GREP_RESULTS_MAX));
        assert_eq!(grep.max_output_bytes, Some(limits::GREP_OUTPUT_BYTES));

        let write = find("kivai_write_file").unwrap().limits();
        assert_eq!(write.max_input_bytes, Some(limits::WRITE_BYTES));

        let edit = find("kivai_edit_file").unwrap().limits();
        assert_eq!(
            edit.max_input_bytes,
            Some(limits::EDIT_BATCH_BYTES),
            "批量 edits 走批量上限；单条片段仍各自守住 WRITE_BYTES"
        );

        for name in ["kivai_run_command", "kivai_shell"] {
            let l = find(name).unwrap().limits();
            assert_eq!(
                l.max_input_bytes,
                Some(limits::CMD_ARGS_BYTES),
                "{name} 的参数总长"
            );
            assert_eq!(
                l.max_output_bytes,
                Some(limits::CMD_OUTPUT_BYTES.saturating_mul(2)),
                "{name} 的 stdout / stderr 各一份"
            );
            assert_eq!(
                l.timeout,
                Some(limits::CMD_TIMEOUT_DEFAULT),
                "{name} 的默认超时"
            );
            assert_eq!(
                l.max_timeout,
                Some(limits::CMD_TIMEOUT_MAX),
                "{name} 的超时上限"
            );
        }

        for (name, timeout, max) in [
            (
                "kivai_ui_windows",
                ui_limits::LIST_TIMEOUT,
                ui_limits::TIMEOUT_MAX,
            ),
            (
                "kivai_ui_controls",
                ui_limits::LIST_TIMEOUT,
                ui_limits::TIMEOUT_MAX,
            ),
            (
                "kivai_ui_wait",
                ui_limits::WAIT_DEFAULT,
                ui_limits::WAIT_MAX,
            ),
            (
                "kivai_ui_act",
                ui_limits::ACT_TIMEOUT,
                ui_limits::TIMEOUT_MAX,
            ),
        ] {
            let l = find(name).unwrap().limits();
            assert_eq!(l.timeout, Some(timeout), "{name} 的默认超时");
            assert_eq!(l.max_timeout, Some(max), "{name} 的超时上限");
        }
    }

    /// `ToolMeta` 是宿主侧的东西，`ToolSpec` 只能有 name/description/parameters。
    /// 这条测试防的是「以后有人把 risk/scope 顺手加进线上声明」，那会把服务商的
    /// schema 校验搞乱，也会让同一份信息出现两处。
    #[test]
    fn tool_meta_is_not_sent_to_the_model() {
        for t in all() {
            let value = serde_json::to_value(t.spec()).expect("ToolSpec 必须能序列化");
            let obj = value.as_object().expect("ToolSpec 必须序列化成对象");
            assert_eq!(
                obj.len(),
                3,
                "{} 的 ToolSpec 多带了字段：{obj:?}",
                t.name()
            );
            for key in ["id", "version", "scope", "risk", "confirmation", "limits"] {
                assert!(
                    !obj.contains_key(key),
                    "{} 的 ToolSpec 不该包含 {key}",
                    t.name()
                );
            }
        }
    }

    /// 一个假的 MCP 工具。只用来证明 [`ToolSet`] 把运行时塞进来的工具和本地那十七个
    /// 拼在同一个名单里——真正的 MCP 工具在 `deep::mcp::tool` 里测。
    struct Fake;

    #[async_trait::async_trait]
    impl Tool for Fake {
        fn name(&self) -> &str {
            "mcp__demo__echo"
        }
        fn description(&self) -> &str {
            "假的 MCP 工具，只给注册表测试用，说明写够长就行。"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn needs_confirmation(&self) -> bool {
            true
        }
        fn risk(&self) -> crate::deep::tools::Risk {
            crate::deep::tools::Risk::Execute
        }
        async fn run(
            &self,
            _args: &serde_json::Value,
            _ctx: &crate::deep::tools::ToolCtx<'_>,
        ) -> Result<String, crate::deep::policy::ToolFailure> {
            Ok("echo".into())
        }
    }

    /// 没有工作目录时：本地工具一个都不该出现，MCP 工具照常出现。
    #[test]
    fn a_tool_set_without_local_tools_still_has_mcp_tools() {
        let set = ToolSet::new(false, vec![Arc::new(Fake)]);
        let names = set.names();
        assert_eq!(names, vec!["mcp__demo__echo"]);
        assert!(set.find("kivai_read_file").is_none(), "没工作目录就没有本地工具");
        assert!(set.find("mcp__demo__echo").is_some());
        assert!(!set.is_empty());
        assert_eq!(set.specs().len(), 1);
        assert_eq!(set.mcp_count(), 1);
        assert_eq!(set.external_count(), 1);
    }

    /// 空集合要能被认出来——提示词靠它决定说不说「这次没有工具」。
    #[test]
    fn an_empty_set_reports_empty() {
        let set = ToolSet::new(false, Vec::new());
        assert!(set.is_empty());
        assert!(set.specs().is_empty());
        assert!(set.names().is_empty());
        assert!(set.find("kivai_read_file").is_none());
        assert_eq!(set.external_count(), 0);
    }

    /// 没有工作目录但挂着附件读取时：工具表里只有那一个同名瘦工具，
    /// 它不归工作目录管，schema 里也不该出现这一轮给不了的 path。
    #[test]
    fn attachment_only_set_advertises_just_the_attachment_reader() {
        let set = ToolSet::new(false, Vec::new()).with_attachment_read();
        assert!(set.has_attachment_read());
        assert!(!set.is_empty());
        assert_eq!(set.names(), vec!["kivai_read_file"]);
        assert_eq!(set.specs().len(), 1);
        let tool = set.find("kivai_read_file").expect("附件读取应可见");
        assert!(!tool.is_local(), "附件读取不碰磁盘，不该被工作目录门禁拦下");
        assert_eq!(tool.required_mode(), PermissionMode::ReadOnly);
        let params = tool.parameters();
        assert!(params["properties"].get("path").is_none(), "{params}");
        assert!(params["properties"].get("paths").is_none(), "{params}");
        assert!(params["properties"].get("attachment").is_some(), "{params}");
        assert_eq!(params["required"], serde_json::json!(["attachment"]));
        // 它不算「工作目录之外」的工具：external_count 只管联网/MCP/扩展这些槽位。
        assert_eq!(set.external_count(), 0);
    }

    /// 有工作目录时这个标记不起作用：拿到的仍是完整的那张本地工具表。
    #[test]
    fn attachment_flag_is_ignored_when_a_workspace_is_present() {
        let set = ToolSet::local_only()
            .with_attachment_read()
            .with_mode(PermissionMode::Full);
        assert!(!set.has_attachment_read());
        assert_eq!(set.names(), names());
        let tool = set.find("kivai_read_file").expect("完整读取在");
        assert!(tool.is_local());
        assert!(tool.parameters()["properties"].get("path").is_some());
    }

    /// 子 Agent 收窄时把它清掉：子 Agent 看不到父会话的附件引用。
    #[test]
    fn restricted_sets_drop_the_attachment_reader() {
        let set = ToolSet::new(false, Vec::new())
            .with_attachment_read()
            .restricted_to(vec!["kivai_read_file".to_string()]);
        assert!(!set.has_attachment_read());
        assert!(set.is_empty());
        assert!(set.find("kivai_read_file").is_none());
    }

    /// `local_only` 和注册表那张表必须同源。
    #[test]
    fn local_only_matches_the_registry() {
        // `local_only` 默认是默认权限；`kivai_browser` 只属于完全权限，要看到
        // 「整张表」得显式切到 Full。
        let set = ToolSet::local_only().with_mode(PermissionMode::Full);
        assert!(!set.is_empty());
        assert_eq!(set.specs().len(), all().len());
        assert_eq!(set.names(), names());
    }

    /// 每个原生工具都必须有转发能力映射。新增工具时漏了这里，扩展就转发不了，
    /// 而且只有装包的人才会发现——所以在注册表测试里当场失败。
    ///
    /// **两个例外是 `kivai_read_page` / `kivai_browser`**：它们碰的是用户浏览器，
    /// 转发给扩展等于把这条通道也开给第三方包。它们和 `kivai_web_*` 一样
    /// **不在表里**，扩展的 `kivai.native(...)` 会被拒。
    #[test]
    fn every_native_tool_has_a_capability() {
        for tool in all() {
            if matches!(
                tool.name(),
                "kivai_read_page" | "kivai_browser" | "kivai_ocr_image"
            ) {
                continue;
            }
            assert!(
                native_capability(tool.name()).is_some(),
                "原生工具「{}」没有 native_capability 映射",
                tool.name()
            );
        }
        assert!(native_capability("kivai_read_page").is_none());
        assert!(native_capability("kivai_browser").is_none());
        // 识别工具的 `ocr.text` 只用来绑模型包（和 `ocr` 块成对），不允许
        // 当作普通动作的转发能力：带 `ocr` 块的插件本来就不能再有动作。
        assert!(native_capability("kivai_ocr_image").is_none());
        assert!(native_capability("kivai_web_search").is_none());
        assert!(native_capability("mcp__demo__echo").is_none());
    }

    /// 仅可查看：写、命令、终端、启动、打开、UI 动作统统**不在表里**。
    ///
    /// 这是「模型看不到」那一半；执行时还有 `agent::run_tool` 的复核。两处都用
    /// `Tool::required_mode`，所以这张名单只要改一处，两边同时变。
    #[test]
    fn read_only_mode_hides_every_tool_that_can_change_the_pc() {
        let set = ToolSet::local_only().with_mode(PermissionMode::ReadOnly);

        for visible in [
            "kivai_list_dir",
            "kivai_read_file",
            "kivai_search_files",
            "kivai_grep",
            "kivai_screenshot",
            "kivai_read_image",
            "kivai_ocr_image",
            "kivai_output",
            "kivai_read_page",
            "kivai_ui_windows",
            "kivai_ui_controls",
            "kivai_ui_wait",
        ] {
            assert!(set.find(visible).is_some(), "仅可查看下「{visible}」该在");
            assert!(
                set.specs().iter().any(|s| s.name == visible),
                "声明里少了「{visible}」"
            );
        }

        for hidden in [
            "kivai_write_file",
            "kivai_edit_file",
            "kivai_run_command",
            "kivai_command_task",
            "kivai_shell",
            "kivai_launch_app",
            "kivai_open",
            "kivai_ui_act",
            "kivai_browser",
        ] {
            assert!(
                set.find(hidden).is_none(),
                "仅可查看下「{hidden}」不该出现在工具表里"
            );
            assert!(
                !set.specs().iter().any(|s| s.name == hidden),
                "仅可查看下声明里不该有「{hidden}」"
            );
            assert!(
                !set.names().iter().any(|n| n == hidden),
                "仅可查看下名字清单里不该有「{hidden}」"
            );
        }

        assert!(!set.is_empty(), "只读工具还在，这一轮不是空的");
    }

    /// 默认权限保留整张表**减去完全权限专属**的那些；完全权限全都有。
    ///
    /// 默认和完全权限的差别原本只在确认和路径范围；`kivai_browser` 是第一个
    /// 真正按档出现的工具，所以这里把它点名钉住：默认权限看不到，完全权限能看到。
    #[test]
    fn full_keeps_the_whole_registry_and_default_hides_browser_control() {
        let default = ToolSet::local_only().with_mode(PermissionMode::Default);
        assert_eq!(default.specs().len(), all().len() - 1);
        assert!(default.find("kivai_browser").is_none(), "默认权限不该有浏览器控制");
        for t in all() {
            if t.name() == "kivai_browser" {
                continue;
            }
            assert!(default.find(t.name()).is_some(), "默认权限少了 {}", t.name());
        }

        let full = ToolSet::local_only().with_mode(PermissionMode::Full);
        assert_eq!(full.specs().len(), all().len());
        assert_eq!(full.names(), names());
        for t in all() {
            assert!(full.find(t.name()).is_some(), "完全权限少了 {}", t.name());
        }
        assert!(full.find("kivai_browser").is_some(), "完全权限该有浏览器控制");
    }

    /// 运行时工具：**扩展声明不按档隐藏，联网/MCP 仍然按档过滤**。
    ///
    /// 2026-11-05 用户定的规则：扩展声明能不能读跟权限档没关系；能不能执行
    /// 由动作自己的 `required_mode` 在 `run_tool` 里判。所以仅可查看下：
    ///
    /// - `ext__…` 依然在 `specs/find/names` 里（模型能读到声明）；
    /// - MCP 工具照旧隐藏；
    /// - 联网只读工具保留。
    #[test]
    fn extension_declarations_stay_visible_while_mcp_still_follows_the_mode() {
        struct ReadOnlyFake;

        #[async_trait::async_trait]
        impl Tool for ReadOnlyFake {
            fn name(&self) -> &str {
                "mcp__demo__read"
            }
            fn description(&self) -> &str {
                "假的只读 MCP 工具，只给注册表测试用，说明写够长就行。"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            fn is_local(&self) -> bool {
                false
            }
            fn required_mode(&self) -> PermissionMode {
                PermissionMode::ReadOnly
            }
            fn needs_confirmation(&self) -> bool {
                false
            }
            fn risk(&self) -> crate::deep::tools::Risk {
                crate::deep::tools::Risk::Read
            }
            async fn run(
                &self,
                _args: &serde_json::Value,
                _ctx: &crate::deep::tools::ToolCtx<'_>,
            ) -> Result<String, crate::deep::policy::ToolFailure> {
                Ok("read".into())
            }
        }

        /// 一个要默认权限的扩展动作，用来证明「声明可见、执行另判」。
        struct ExtAction;

        #[async_trait::async_trait]
        impl Tool for ExtAction {
            fn name(&self) -> &str {
                "ext__demo__write"
            }
            fn description(&self) -> &str {
                "假的扩展写动作，只给注册表测试用，说明写够长就行。"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            fn is_local(&self) -> bool {
                false
            }
            async fn run(
                &self,
                _args: &serde_json::Value,
                _ctx: &crate::deep::tools::ToolCtx<'_>,
            ) -> Result<String, crate::deep::policy::ToolFailure> {
                Ok("ext".into())
            }
        }

        let set = ToolSet::new(true, vec![Arc::new(Fake), Arc::new(ReadOnlyFake)])
            .with_ext(vec![Arc::new(ExtAction)])
            .with_web(vec![Arc::new(ReadOnlyFake)])
            .with_mode(PermissionMode::ReadOnly);

        assert_eq!(set.mcp_count(), 1, "默认权限档的 MCP 工具要隐藏");
        assert_eq!(
            set.ext_count(),
            1,
            "扩展声明不按权限档隐藏：仅可查看下也要能读到"
        );
        assert_eq!(set.web_count(), 1, "联网是只读的，保留");
        assert_eq!(set.external_count(), 3);

        // 扩展动作也算「工作目录之外的工具」：没有工作目录时它们仍在表里，
        // 提示词不能再说「手里什么都没有」。
        let ext_only =
            ToolSet::new(false, Vec::new()).with_ext(vec![Arc::new(ExtAction)]);
        assert_eq!(ext_only.ext_count(), 1);
        assert_eq!(ext_only.external_count(), 1);
        assert!(set.find("mcp__demo__read").is_some());
        assert!(set.find("mcp__demo__echo").is_none(), "MCP 仍按档过滤");
        assert!(set.find("ext__demo__write").is_some(), "扩展声明要查得到");
        assert!(
            set.specs().iter().any(|s| s.name == "ext__demo__write"),
            "声明列表里要有扩展动作"
        );
        assert!(
            set.names().iter().any(|n| n == "ext__demo__write"),
            "名字清单里也要有：{:?}",
            set.names()
        );
        // 查得到不等于能执行：`run_tool` 会按这个值拒绝仅可查看下的写动作。
        assert_eq!(
            set.find("ext__demo__write").unwrap().required_mode(),
            PermissionMode::Default
        );
        assert_eq!(set.mcp_count() + set.ext_count() + set.web_count(), 3);
        assert!(
            !set.names().iter().any(|n| n == "mcp__demo__echo"),
            "名字清单也得过滤：{:?}",
            set.names()
        );
    }

    /// 长期记忆检索是「工作目录之外」的工具：无工作目录时它也让集合非空，
    /// 否则提示词会一边说「没有任何工具」、一边把工具发出去。
    #[test]
    fn a_memory_tool_keeps_the_set_non_empty_and_counts_as_external() {
        struct MemoryFake;

        #[async_trait::async_trait]
        impl Tool for MemoryFake {
            fn name(&self) -> &str {
                "kivai_memory_search"
            }
            fn description(&self) -> &str {
                "假的记忆检索工具，只给注册表测试用，说明写够长就行。"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object" })
            }
            fn is_local(&self) -> bool {
                false
            }
            fn required_mode(&self) -> PermissionMode {
                PermissionMode::ReadOnly
            }
            fn risk(&self) -> crate::deep::tools::Risk {
                crate::deep::tools::Risk::Read
            }
            async fn run(
                &self,
                _args: &serde_json::Value,
                _ctx: &crate::deep::tools::ToolCtx<'_>,
            ) -> Result<String, crate::deep::policy::ToolFailure> {
                Ok("memory".into())
            }
        }

        let set = ToolSet::new(false, Vec::new())
            .with_memory(vec![Arc::new(MemoryFake)])
            .with_mode(PermissionMode::ReadOnly);
        assert!(!set.is_empty());
        assert_eq!(set.memory_count(), 1);
        assert_eq!(set.external_count(), 1);
        assert!(set.find("kivai_memory_search").is_some());
        assert!(set.specs().iter().any(|s| s.name == "kivai_memory_search"));
        assert!(set.names().iter().any(|n| n == "kivai_memory_search"));

        // 子 Agent 收窄时清掉它。
        let narrowed = ToolSet::new(false, Vec::new())
            .with_memory(vec![Arc::new(MemoryFake)])
            .restricted_to(["kivai_read_file".to_string()]);
        assert_eq!(narrowed.memory_count(), 0);
        assert!(narrowed.find("kivai_memory_search").is_none());
    }

    /// 一个带组的假工具：只给按需加载的分组测试用。
    struct Canned {
        name: &'static str,
        group: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl Tool for Canned {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "假的按需工具，只给注册表测试用，说明写够长就行。"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn is_local(&self) -> bool {
            false
        }
        fn group(&self) -> Option<&str> {
            self.group
        }
        fn required_mode(&self) -> PermissionMode {
            PermissionMode::ReadOnly
        }
        async fn run(
            &self,
            _args: &serde_json::Value,
            _ctx: &crate::deep::tools::ToolCtx<'_>,
        ) -> Result<String, crate::deep::policy::ToolFailure> {
            Ok(String::new())
        }
    }

    /// **按需加载的分组是完备的**：每个可见工具要么常驻（core / 元工具），
    /// 要么恰好属于一个组。二者都不是的工具会从请求里消失、又不在索引里——
    /// 模型既看不到它，也学不到「该去加载哪个组」，等于这个工具不存在。
    ///
    /// 这条守卫盯着的是**槽位和分组两处各自演化的风险**：以后新加一个槽位、
    /// 忘了在 `groups()` 里推一次，工具会静默从请求里掉出去，只在用户抱怨
    /// 「模型不会用某功能」时才被发现。
    #[test]
    fn every_visible_tool_is_core_or_in_exactly_one_group() {
        let activation = Arc::new(ActivationState::new());
        activation.prepare(ToolLoading::On, false);
        let set = ToolSet::local_only()
            .with_activation(activation)
            .with_meta(vec![Arc::new(Canned {
                name: "kivai_load",
                group: None,
            })])
            .with_memory(vec![Arc::new(Canned {
                name: "kivai_memory_search",
                group: Some("memory"),
            })])
            .with_docs(vec![Arc::new(Canned {
                name: "kivai_extension_doc",
                group: Some("extension"),
            })])
            .with_plan(vec![Arc::new(Canned {
                name: "kivai_plan",
                group: Some("plan"),
            })])
            .with_relay(vec![
                Arc::new(Canned {
                    name: "kivai_relay_dispatch",
                    group: Some("relay"),
                }),
                Arc::new(Canned {
                    name: "kivai_relay_status",
                    group: Some("relay"),
                }),
            ])
            .with_skills(vec![Arc::new(Canned {
                name: "kivai_skill",
                group: Some("skill"),
            })]);

        let specs: HashSet<String> = set.specs().into_iter().map(|s| s.name).collect();
        assert!(specs.contains("kivai_load"), "元工具永远在请求里");
        assert!(specs.contains("kivai_read_file"), "core 永远在请求里");

        let mut seen: HashSet<String> = HashSet::new();
        for group in set.groups() {
            for name in &group.tools {
                assert!(seen.insert(name.clone()), "{name} 同时出现在不止一个组里");
                assert!(
                    !specs.contains(name),
                    "{name} 属于按需组，加载前不该进请求"
                );
            }
        }

        for name in set.names() {
            assert!(
                specs.contains(&name) || seen.contains(&name),
                "{name} 既不在请求里，也没进任何组的索引"
            );
        }

        // 组顺序是静态的：能力型组按「规划 → 派活 → 查资料」排。
        let groups = set.groups();
        let ids: Vec<String> = groups.iter().map(|g| g.id.clone()).collect();
        let capability: Vec<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| matches!(*id, "plan" | "relay" | "skill" | "extension" | "memory"))
            .collect();
        assert_eq!(
            capability,
            ["plan", "relay", "skill", "extension", "memory"],
            "能力型组的顺序变了；索引顺序影响前缀缓存：{ids:?}"
        );
    }

    /// **常驻工具的声明有预算。**
    ///
    /// 工具声明的 token 是每一轮都付的：新增一个工具、或把某个工具的说明
    /// 越写越长，代价不是写在提示词里的那一眼，而是每次请求的固定开销。
    /// 2026-12-05 把计划/外部任务/技能/扩展文档/记忆移进按需组之后，请把
    /// 上限往下调，别把「省下来的」又慢慢长回去。
    ///
    /// 口径：`serde_json::to_string(&specs())` 的 UTF-8 字节数（中文一个字
    /// 三字节；比字符数更接近服务商侧计费/窗口的算法）。
    #[test]
    fn core_tool_payload_stays_within_budget() {
        let activation = Arc::new(ActivationState::new());
        activation.prepare(ToolLoading::On, false);
        let set = ToolSet::local_only()
            .with_activation(activation)
            .with_meta(vec![Arc::new(Canned {
                name: "kivai_load",
                group: None,
            })]);
        let json = serde_json::to_string(&set.specs()).unwrap();
        let bytes = json.len();
        // 2026-12-05 实测 16,552 字节（默认权限档，不含联网/扩展/MCP）。
        // 2026-12-13 终端按使用频次转常驻（用户拍板），它现在也算在这份预算里；
        // 上限仍是 21,000——再涨就说明又常驻了没确认过的东西。
        assert!(
            bytes < 21_000,
            "常驻工具声明涨到 {bytes} 字节；能按需加载的别再常驻"
        );
    }

    /// 本地和 MCP 撞名时，本地优先——但正常不会撞（MCP 带 `mcp__` 前缀）。
    #[test]
    fn local_tools_win_on_a_name_collision() {
        struct Shadow;
        #[async_trait::async_trait]
        impl Tool for Shadow {
            fn name(&self) -> &str {
                "kivai_read_file"
            }
            fn description(&self) -> &str {
                "影子工具，撞名测试用，说明写够长就行。"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object" })
            }
            async fn run(
                &self,
                _args: &serde_json::Value,
                _ctx: &crate::deep::tools::ToolCtx<'_>,
            ) -> Result<String, crate::deep::policy::ToolFailure> {
                Ok(String::new())
            }
        }

        // 切到 Full 才看得到整张表（默认权限会少掉 `kivai_browser`），
        // 这样「多了一个影子工具」仍然是 +1。
        let set = ToolSet::new(true, vec![Arc::new(Shadow)]).with_mode(PermissionMode::Full);
        assert_eq!(set.find("kivai_read_file").unwrap().description(), find("kivai_read_file").unwrap().description());
        assert_eq!(set.names().len(), all().len() + 1);
    }

    /// 终端和应用/窗口这一类工具也是常驻的；和文件工具同一口径钉预算。
    #[test]
    fn action_tool_schemas_stay_within_budget() {
        for (name, desc_max, params_max) in [
            ("kivai_shell", 325, 355),
            ("kivai_launch_app", 210, 135),
            ("kivai_open", 160, 118),
            ("kivai_output", 105, 285),
            ("kivai_ui_windows", 205, 180),
            ("kivai_ui_controls", 215, 760),
            ("kivai_ui_wait", 135, 545),
            ("kivai_ui_act", 380, 1030),
        ] {
            let spec = find(name).unwrap().spec();
            let desc = spec.description.chars().count();
            assert!(
                desc <= desc_max,
                "{name} 说明长到 {desc} 字：{}",
                spec.description
            );
            let params = serde_json::to_string(&spec.parameters).unwrap();
            let chars = params.chars().count();
            assert!(
                chars <= params_max,
                "{name} 参数 schema 长到 {chars} 字：{params}"
            );
        }
    }

    /// 压短说明时不能丢掉「用错了很费事」的那几句。
    #[test]
    fn action_tool_descriptions_keep_their_key_contracts() {
        // 终端：确认与沙箱边界。
        let shell = find("kivai_shell").unwrap().description();
        let backend = crate::deep::tools::shell_backend::ShellBackend::current()
            .expect("测试机上至少该有 PowerShell");
        for word in [backend.label(), "每一次", "不是沙箱", "进程树", "120"] {
            assert!(shell.contains(word), "kivai_shell 说明丢了「{word}」：{shell}");
        }
        // 应用启动：只认名字、看不到内容。
        let launch = find("kivai_launch_app").unwrap().description();
        for word in ["开始菜单", "名字", "路径"] {
            assert!(
                launch.contains(word),
                "kivai_launch_app 说明丢了「{word}」：{launch}"
            );
        }
        // 产出登记：只登记已存在的东西、脚本不许登记。
        let output = find("kivai_output").unwrap().description();
        for word in ["已经存在", "可执行文件", "点开等于运行"] {
            assert!(
                output.contains(word),
                "kivai_output 说明丢了「{word}」：{output}"
            );
        }
        // UI 四件：先列、逐字匹配、放行范围。
        let windows = find("kivai_ui_windows").unwrap().description();
        assert!(windows.contains("逐字"), "{windows}");
        let controls = find("kivai_ui_controls").unwrap().description();
        for word in ["path=[...]", "逐字", "250"] {
            assert!(
                controls.contains(word),
                "kivai_ui_controls 说明丢了「{word}」：{controls}"
            );
        }
        let wait = find("kivai_ui_wait").unwrap().description();
        for word in ["200ms", "逐字", "8 秒"] {
            assert!(wait.contains(word), "kivai_ui_wait 说明丢了「{word}」：{wait}");
        }
        let act = find("kivai_ui_act").unwrap().description();
        for word in [
            "本轮都允许操作这个窗口",
            "逐字",
            "{}",
            "一次一个动作",
            "没有截图",
        ] {
            assert!(act.contains(word), "kivai_ui_act 说明丢了「{word}」：{act}");
        }
    }

    /// 四条文件工具的声明每轮都付；这次压短了，用预算钉住。
    /// 口径同 `core_tool_payload_stays_within_budget`：参数字符串按 JSON 字符数。
    #[test]
    fn file_tool_schemas_stay_within_budget() {
        for (name, desc_max, params_max) in [
            ("kivai_read_file", 400, 620),
            ("kivai_search_files", 205, 210),
            ("kivai_list_dir", 120, 105),
        ] {
            let spec = find(name).unwrap().spec();
            let desc = spec.description.chars().count();
            assert!(
                desc <= desc_max,
                "{name} 说明长到 {desc} 字：{}",
                spec.description
            );
            let params = serde_json::to_string(&spec.parameters).unwrap();
            let chars = params.chars().count();
            assert!(
                chars <= params_max,
                "{name} 参数 schema 长到 {chars} 字：{params}"
            );
        }
    }

    /// 弱模型可能只扫工具说明：这些「用错了会很费事」的提醒不能压没。
    #[test]
    fn file_tool_descriptions_keep_their_key_contracts() {
        let cases: &[(&str, &[&str])] = &[
            (
                "kivai_read_file",
                &[
                    "行号",
                    "kivai_edit_file",
                    "256 KB",
                    "没变",
                    "二进制",
                    "kivai_read_image",
                    "kivai_list_dir",
                    "PDF",
                    "pages",
                    "attachment",
                ],
            ),
            (
                "kivai_search_files",
                &["文件名", "200", "kivai_grep", "kivai_list_dir"],
            ),
            ("kivai_list_dir", &["kivai_read_file"]),
        ];
        for (name, words) in cases {
            let d = find(name).unwrap().description();
            for word in *words {
                assert!(d.contains(word), "{name} 的说明漏了「{word}」：{d}");
            }
        }
    }
}

/// 按组加载的工具平时不进请求，加载后才每轮付；压短后同样钉预算。
#[cfg(test)]
mod group_tool_budget {
    use super::*;

    #[test]
    fn group_tool_schemas_stay_within_budget() {
        for (name, desc_max, params_max) in [
            ("kivai_screenshot", 225, 200),
            ("kivai_read_image", 150, 125),
            ("kivai_ocr_image", 210, 125),
            ("kivai_read_page", 105, 35),
            ("kivai_browser", 210, 370),
        ] {
            let spec = find(name).unwrap().spec();
            let desc = spec.description.chars().count();
            assert!(
                desc <= desc_max,
                "{name} 说明长到 {desc} 字：{}",
                spec.description
            );
            let params = serde_json::to_string(&spec.parameters).unwrap();
            let chars = params.chars().count();
            assert!(
                chars <= params_max,
                "{name} 参数 schema 长到 {chars} 字：{params}"
            );
        }
    }

    #[test]
    fn group_tool_descriptions_keep_their_key_contracts() {
        let shot = find("kivai_screenshot").unwrap().description();
        for word in ["逐字", "没最小化", "抢焦点"] {
            assert!(shot.contains(word), "kivai_screenshot 丢了「{word}」：{shot}");
        }
        let image = find("kivai_read_image").unwrap().description();
        for word in ["20 MB", "4000 万像素", "kivai_read_file"] {
            assert!(image.contains(word), "kivai_read_image 丢了「{word}」：{image}");
        }
        let ocr = find("kivai_ocr_image").unwrap().description();
        for word in ["本机", "云端", "kivai_read_file", "kivai_read_image", "5 万字"] {
            assert!(ocr.contains(word), "kivai_ocr_image 丢了「{word}」：{ocr}");
        }
        let page = find("kivai_read_page").unwrap().description();
        for word in ["明确要求", "只能读"] {
            assert!(page.contains(word), "kivai_read_page 丢了「{word}」：{page}");
        }
        let browser = find("kivai_browser").unwrap().description();
        for word in ["完全权限", "new_tab", "kivai_read_page"] {
            assert!(browser.contains(word), "kivai_browser 丢了「{word}」：{browser}");
        }
    }
}
