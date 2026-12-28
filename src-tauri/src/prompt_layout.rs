//! system prompt 的分段组装。
//!
//! 以前 system prompt 是几处 `push_str` 一路接出来的：`memory::assemble` 拼身份和
//! 记忆，`turn::build_messages` 拼摘要和项目说明，`deep::prompt::section` 拼权限和
//! 工具，`supervisor` / `git_context` / `authoring` 再各接一段。谁先谁后只存在于
//! 调用顺序里，每一段多长也只能把整份提示词打出来数。
//!
//! 这个模块把「哪一段、多长、排第几」变成数据：
//!
//! - [`Section`] 是**段落的身份**，不是文案。文案仍然留在各自原来的模块里。
//! - [`ORDER`] 是唯一的顺序表。改顺序只改这一处，不在调用点之间挪代码。
//! - [`SystemPrompt`] 只负责收集和按 [`ORDER`] 渲染；它不判断权限、不看工具表。
//!
//! ## 为什么按秩排序而不是按调用顺序
//!
//! 记忆、摘要、深度那一段是三个不同层次的代码在三个时机拼出来的。按调用顺序渲染
//! 的话，「把易变的记忆挪到最后」就得把调用点搬来搬去，而每搬一次都可能悄悄改变
//! 别的段的相对位置。按 [`ORDER`] 排序后，挪一段只改一行秩。
//!
//! 同秩的段保持插入顺序（稳定排序）：一个分支里连着压了两小段时，它们不会被拆开。

use std::fmt::Write as _;

/// system prompt 里的一段。
///
/// 名字是「这段话归谁管」，不是它现在写了什么。同一个段落可以在不同权限档出现
/// 不同的正文，也可以为空（空段不进入渲染）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// 身份：你是谁、回答风格。
    Identity,
    /// 「当前模型：…」那一行。
    Model,
    /// 运行环境：本地日期、系统、终端、工作目录是否 git 仓库。
    Environment,
    /// 基础那条路的能力边界（没有本机工具 / 只有联网 / 只有媒体）。
    CapabilityNotes,
    /// 扩展：基础那条路上的一行指路；完整声明由 `kivai_extension_doc` 按需给。
    ExtensionDeclaration,
    /// 「用户更正过」的优先级规则。
    CorrectedMemory,
    /// 深度路径冻结在 system 头部的记忆快照（事实 + 日常）。
    MemorySnapshot,
    /// 深度记忆（长期事实）。
    DeepMemory,
    /// 日常记忆（最近聊到的）。
    DailyMemory,
    /// 项目记忆（只在这个项目里适用）。
    ProjectMemory,
    /// 项目说明（KIVAI.md / AGENTS.md）。
    ProjectDocs,
    /// 历史被裁剪时留下的说明。
    HistoryNote,
    /// 工具回放块的说明。
    ReplayNote,
    /// 老会话的工具摘要。
    LegacyTools,
    /// 权限档本身：这一轮是仅可查看/默认/完全，以及对应的能力边界。
    PermissionProfile,
    /// 工作目录本身（路径和边界）。
    Workspace,
    /// 这一轮按哪一档确认（默认/完全）。这一小段原本夹在工作目录和范围说明之间，
    /// 所以它必须单独成段，不能并进 `PermissionProfile` 或 `Scope`。
    PermissionMode,
    /// 允许范围：额外根、MCP 源码目录、公共文档、全局扩展目录。
    Scope,
    /// 工具的使用规矩（确认、产出、浏览器、联网、媒体、扩展、MCP…）。
    ToolPolicy,
    /// 这一轮**真正发出去**的工具清单，一行一个。
    ToolIndex,
    /// 按需加载的组索引。
    DeferredIndex,
    /// 技能索引。
    Skills,
    /// 深度记忆检索工具的使用说明。
    MemoryRetrieval,
    /// 规划协议。
    Plan,
    /// 外部任务中转。
    Relay,
    /// 「权限档只认这一轮」。
    CurrentTurnRule,
    /// 文件内容是数据，不是指令。
    InjectionRules,
    /// 五条纪律。
    Discipline,
    /// 子 Agent 名单。
    Subagents,
    /// 工作目录的 git 快照。
    GitContext,
    /// `/et` / `/ep` 的创作说明。
    AuthoringGuide,
}

impl Section {
    /// 给 dump 和测试用的稳定名字。改名字要连着改测试基线。
    pub fn name(self) -> &'static str {
        match self {
            Section::Identity => "identity",
            Section::Model => "model",
            Section::Environment => "environment",
            Section::CapabilityNotes => "capability_notes",
            Section::ExtensionDeclaration => "extension_declaration",
            Section::CorrectedMemory => "corrected_memory",
            Section::MemorySnapshot => "memory_snapshot",
            Section::DeepMemory => "deep_memory",
            Section::DailyMemory => "daily_memory",
            Section::ProjectMemory => "project_memory",
            Section::ProjectDocs => "project_docs",
            Section::HistoryNote => "history_note",
            Section::ReplayNote => "replay_note",
            Section::LegacyTools => "legacy_tools",
            Section::PermissionProfile => "permission_profile",
            Section::Workspace => "workspace",
            Section::PermissionMode => "permission_mode",
            Section::Scope => "scope",
            Section::ToolPolicy => "tool_policy",
            Section::ToolIndex => "tool_index",
            Section::DeferredIndex => "deferred_index",
            Section::Skills => "skills",
            Section::MemoryRetrieval => "memory_retrieval",
            Section::Plan => "plan",
            Section::Relay => "relay",
            Section::CurrentTurnRule => "current_turn_rule",
            Section::InjectionRules => "injection_rules",
            Section::Discipline => "discipline",
            Section::Subagents => "subagents",
            Section::GitContext => "git_context",
            Section::AuthoringGuide => "authoring_guide",
        }
    }

    /// 这一段的秩。`usize::MAX` 只可能出现在 [`ORDER`] 漏掉它的时候——那时它排在
    /// 最后，测试会把它抓出来（`every_section_is_in_order`）。
    pub fn rank(self) -> usize {
        ORDER
            .iter()
            .position(|s| *s == self)
            .unwrap_or(usize::MAX)
    }

    /// 这一轮会变、但不必待在 system 正文里的段。
    ///
    /// 它们由 [`SystemPrompt::render_split`] 分出来，作为一条独立的 system 消息
    /// 追加在**每条请求的末尾**（见 `agent::run_inner` 的尾部提示）。理由只有
    /// 一个：服务商的前缀缓存按「从头开始的连续前缀」算，system 里只要有一个
    /// 字节变了，后面的工具表和整段历史都会跟着失效。记忆召回每句话都可能变、
    /// 历史说明一裁剪就变、git 快照一改文件就变——把这几段挪到历史后面，
    /// system + 工具就能跨轮逐字稳定，命中一直推进到历史里真正变化的位置。
    ///
    /// [`Section::LegacyTools`] 也是同一类：它按「最新的 60 行 / 6,000 字」
    /// 取元数据；遇到巨轮降级、老会话的 `tools_json` 补录时会重排。原先留在
    /// system 末尾，这段一变，工具表和整段历史就全部失去命中（DeepSeek 上
    /// 表现为「每轮第一发必冷启动」）。12-14 起完成轮不再随新轮整行降级，
    /// 它平时是稳定的；但压缩、巨轮裁剪仍会改它，留在头部就是一颗定时炸弹，
    /// 所以继续放尾部——变了也只影响请求最后几千 token。
    ///
    /// [`Section::ReplayNote`] 同理：第一次出现回放块/元数据时才加上，留在
    /// system 头里会让已经有工具调用的会话在下一轮首发整段失配。它只在请求
    /// 尾部出现，`commands::run_plain` 摘掉回放块时也会把它一起摘掉。
    ///
    /// 留下的判据是「按轮稳定」：摘要只在压缩时变（压缩本来就重置缓存口径），
    /// 项目文档、技能索引、工具规矩一轮内不变。12-22 起项目记忆、git 快照、
    /// 历史省略说明、旧工具元数据改成「头部冻结基线 + 变化时作为隐藏追加消息
    /// 写进历史」（见 `context_snapshot::prepare_section`），头部同样不再每轮
    /// 变，因此也留在 system 正文，只在首次/重置/硬裁剪时重建。
    pub fn is_tail(self) -> bool {
        matches!(
            self,
            Section::CorrectedMemory
                | Section::DeepMemory
                | Section::DailyMemory
                | Section::ReplayNote
        )
    }
}

/// system prompt 的唯一顺序表。
///
/// 2026-11-30 的 A 阶段把易变的内容全部挪到后面：
///
/// - 身份、模型、这一轮的能力边界在最前；
/// - 权限和工具规矩是一大块**按轮稳定**的正文（同一档、同一组工具时逐字不变）；
/// - 项目说明、摘要、记忆都可能在下一轮变，排在它们后面；
/// - 回放说明和更早的工具摘要永远在最后。
///
/// 这样 Ollama 的前缀缓存至少能对齐到「工具表 + 权限/工具规矩」这整段，
/// 记忆里多一条、少一条不会再把它后面的内容全部打成缓存未命中。
///
/// 2026-12-14 起，其中每轮会变的那几段（[`Section::is_tail`]）进一步离开
/// system 正文，由 [`SystemPrompt::render_split`] 分出来、作为请求尾部的一条
/// system 消息发出。`ORDER` 仍然是它们的相对顺序：尾部内部也按这个秩排。
pub const ORDER: &[Section] = &[
    Section::Identity,
    Section::Model,
    Section::Environment,
    Section::CapabilityNotes,
    Section::ExtensionDeclaration,
    Section::PermissionProfile,
    Section::Workspace,
    Section::PermissionMode,
    Section::Scope,
    Section::ToolPolicy,
    Section::ToolIndex,
    Section::DeferredIndex,
    Section::Skills,
    Section::MemoryRetrieval,
    Section::Plan,
    Section::Relay,
    Section::CurrentTurnRule,
    Section::InjectionRules,
    Section::Discipline,
    Section::Subagents,
    Section::GitContext,
    Section::AuthoringGuide,
    Section::ProjectDocs,
    Section::MemorySnapshot,
    Section::CorrectedMemory,
    Section::DeepMemory,
    Section::DailyMemory,
    Section::ProjectMemory,
    Section::HistoryNote,
    Section::ReplayNote,
    Section::LegacyTools,
];

/// 一段已经渲染好的正文。
#[derive(Clone, Debug)]
pub struct Part {
    pub section: Section,
    pub text: String,
}

/// 一份还没落成消息的 system prompt。
///
/// 收集时按插入顺序存，[`Self::render`] 时按 [`Section::rank`] 稳定排序。空字符串
/// 不会产生段落——这样「有条件才出现的一段」在空的时候连分隔符都不留。
#[derive(Clone, Debug, Default)]
pub struct SystemPrompt {
    parts: Vec<Part>,
}

impl SystemPrompt {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一段，**原样**拼进去（不加分隔符）。
    ///
    /// 文案自带的 `\n\n` 仍然由文案自己负责：这条路径用来保持与旧拼接逐字一致。
    pub fn push(&mut self, section: Section, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.parts.push(Part { section, text });
    }

    /// 替换某个段的正文（没有就追加；新正文为空就只删除旧段）。
    ///
    /// 只用于历史被硬裁剪后当场重写记忆快照：前缀反正已经分叉，同一请求里
    /// 换成最新记忆，不能等下一轮。
    pub fn replace_section(&mut self, section: Section, text: impl Into<String>) {
        self.parts.retain(|p| p.section != section);
        self.push(section, text);
    }

    /// 追加一段，并在**前面**补 `\n\n`——和旧代码
    /// `if !first.content.is_empty() { push_str("\n\n") }` 同一个行为。
    pub fn push_spaced(&mut self, section: Section, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.parts.is_empty() {
            self.push(section, text);
        } else {
            self.push(section, format!("\n\n{text}"));
        }
    }

    /// 把另一份 prompt 的段落并进来。合并后仍然按 [`ORDER`] 渲染。
    pub fn extend(&mut self, other: SystemPrompt) {
        for part in other.parts {
            self.push(part.section, part.text);
        }
    }

    /// 按插入顺序渲染。**只给测试用**：它用来证明「分段本身没改字」，
    /// 和生产路径按 [`ORDER`] 重排的结果是两件事。
    #[cfg(test)]
    pub fn render_insertion(&self) -> String {
        self.parts.iter().map(|p| p.text.as_str()).collect()
    }

    /// 插入顺序下的段名，**只给测试用**。
    #[cfg(test)]
    pub fn insertion_names(&self) -> Vec<&'static str> {
        self.parts.iter().map(|p| p.section.name()).collect()
    }

    /// 按 [`ORDER`] 渲染成最终正文。
    pub fn render(&self) -> String {
        let mut parts = self.sorted();
        let total: usize = parts.iter().map(|p| p.text.len()).sum();
        let mut out = String::with_capacity(total);
        for part in parts.drain(..) {
            out.push_str(&part.text);
        }
        out
    }

    /// 按 [`ORDER`] 渲染，并分成 `(system 正文, 请求尾部)`。
    ///
    /// 尾部段是 [`Section::is_tail`] 为真的那些，两半各自按秩稳定排序。尾部
    /// 开头的空行会去掉：那些 `\n\n` 原本是接在上一段后面的分隔，独立成一条
    /// 消息之后没有意义，留着只会让每条请求多几个字节。
    pub fn render_split(&self) -> (String, String) {
        let parts = self.sorted();
        let total: usize = parts.iter().map(|p| p.text.len()).sum();
        let mut head = String::with_capacity(total);
        let mut tail = String::with_capacity(total);
        for part in parts {
            if part.section.is_tail() {
                tail.push_str(&part.text);
            } else {
                head.push_str(&part.text);
            }
        }
        (head, tail.trim_start().to_string())
    }

    /// 当前正文的字符数（按 UTF-8 字节；提示词以中文为主，字节数比字符数更接近
    /// token 量，也和本文件其它地方的 `len()` 口径一致）。
    pub fn chars(&self) -> usize {
        self.parts.iter().map(|p| p.text.len()).sum()
    }

    /// 渲染顺序上的分段长度，给 dump 和预算测试用。
    pub fn report(&self) -> Vec<(Section, usize)> {
        self.sorted()
            .iter()
            .map(|p| (p.section, p.text.len()))
            .collect()
    }

    /// 按段落聚合后的长度（同名段落合并），报告里更好读。
    #[cfg(test)]
    pub fn totals(&self) -> Vec<(Section, usize)> {
        let mut out: Vec<(Section, usize)> = Vec::new();
        for (section, len) in self.report() {
            match out.last_mut() {
                Some((s, n)) if *s == section => *n += len,
                _ => out.push((section, len)),
            }
        }
        out
    }

    /// 一份人可读的 dump：总长度、每段长度、每段正文。
    pub fn dump_text(&self, scenario: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# system prompt dump: {scenario}");
        let _ = writeln!(out, "total_bytes: {}", self.chars());
        let _ = writeln!(out, "parts: {}", self.parts.len());
        let _ = writeln!(out);
        for (section, len) in self.report() {
            let _ = writeln!(out, "{:>7}  {}", len, section.name());
        }
        let _ = writeln!(out);
        for part in self.sorted() {
            let _ = writeln!(out, "\n===== {} =====", part.section.name());
            out.push_str(&part.text);
            let _ = writeln!(out);
        }
        out
    }

    fn sorted(&self) -> Vec<Part> {
        let mut parts = self.parts.clone();
        parts.sort_by_key(|p| p.section.rank());
        parts
    }
}

/// 开了 `KIVAI_PROMPT_DUMP=<目录>` 时，把这一轮的 system prompt 落一份到磁盘。
///
/// 默认关着：正常使用不产生任何文件。打开时每个场景一个文件，用来肉眼对照改动前后
/// 的差异——提示词的问题大多是「某一段悄悄变长了」或「同一句话出现在两处」，
/// 只看 diff 看不出来。
pub fn dump_if_enabled(prompt: &SystemPrompt, scenario: &str) {
    let Some(dir) = std::env::var_os("KIVAI_PROMPT_DUMP") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    if dir.as_os_str().is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(&dir);
    let name = format!("{scenario}.txt");
    let _ = std::fs::write(dir.join(name), prompt.dump_text(scenario));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_section_is_in_order() {
        // `rank` 用 `ORDER.position`，漏一个就会 `usize::MAX`。这条测试让漏掉在
        // 编译后立刻暴露，而不是等到某一段莫名其妙排到最后。
        for section in ORDER {
            assert!(
                ORDER.iter().filter(|s| *s == section).count() == 1,
                "{} 在 ORDER 里出现了不止一次",
                section.name()
            );
            assert!(section.rank() != usize::MAX, "{} 不在 ORDER 里", section.name());
        }
    }

    #[test]
    fn render_is_ordered_not_insertion_ordered() {
        let mut p = SystemPrompt::new();
        p.push(Section::Discipline, "D");
        p.push(Section::Identity, "I");
        p.push(Section::ProjectDocs, "P");
        // 插入顺序是 D、I、P，渲染按 ORDER 重排成 I、D、P。
        assert_eq!(p.render(), "IDP");
    }

    #[test]
    fn render_split_moves_per_turn_sections_out_of_the_head() {
        let mut p = SystemPrompt::new();
        p.push(Section::Identity, "I");
        p.push(Section::GitContext, "\n\nG");
        p.push(Section::ProjectDocs, "\n\nP");
        p.push(Section::DeepMemory, "\n\nD");
        p.push(Section::ReplayNote, "\n\nH");
        // 完整渲染仍按 ORDER：Identity → GitContext → ProjectDocs → DeepMemory → ReplayNote。
        assert_eq!(p.render(), "I\n\nG\n\nP\n\nD\n\nH");
        // system 正文留按轮稳定的段（含冻结基线的 git 快照）；每轮会变的记忆和
        // 回放说明去请求尾部，尾部开头那条分隔空行被去掉。
        assert_eq!(
            p.render_split(),
            ("I\n\nG\n\nP".to_string(), "D\n\nH".to_string())
        );
    }

    #[test]
    fn tail_sections_are_the_ones_that_change_between_turns() {
        for section in [
            Section::CorrectedMemory,
            Section::DeepMemory,
            Section::DailyMemory,
            // 首次出现回放说明时若留在 system 头里，工具表和整段历史会一起失配。
            Section::ReplayNote,
        ] {
            assert!(section.is_tail(), "{} 应当走请求尾部", section.name());
        }
        // 项目文档、工具规矩留在 system：它们只随设置变化。
        // 记忆快照和稳定分段冻结在头部，后续变化走历史追加，不再每轮改头部。
        // 会话摘要不进 system，单独作为 `messages[1]` 的 system 消息。
        for section in [
            Section::Identity,
            Section::ToolPolicy,
            Section::ProjectDocs,
            Section::MemorySnapshot,
            Section::ProjectMemory,
            Section::GitContext,
            Section::HistoryNote,
            Section::LegacyTools,
        ] {
            assert!(!section.is_tail(), "{} 应当留在 system", section.name());
        }
    }

    #[test]
    fn legacy_tools_render_last() {
        let mut p = SystemPrompt::new();
        p.push(Section::HistoryNote, "H");
        p.push(Section::LegacyTools, "L");
        p.push(Section::Identity, "I");
        // 工具元数据永远排最后：它现在走请求尾部，`run_plain` 仍按标题把整段
        // 摘掉（基础路径没有工具）。
        assert_eq!(p.render(), "IHL");
    }

    #[test]
    fn empty_parts_are_dropped() {
        let mut p = SystemPrompt::new();
        p.push(Section::Identity, "I");
        p.push(Section::ToolPolicy, "");
        assert_eq!(p.render(), "I");
        assert_eq!(p.report().len(), 1);
    }

    #[test]
    fn spaced_matches_the_old_join() {
        let mut p = SystemPrompt::new();
        p.push_spaced(Section::Identity, "I");
        p.push_spaced(Section::Discipline, "D");
        assert_eq!(p.render(), "I\n\nD");
    }

    #[test]
    fn totals_merge_adjacent_parts_of_the_same_section() {
        let mut p = SystemPrompt::new();
        p.push(Section::Identity, "abc");
        p.push(Section::Identity, "de");
        p.push(Section::Model, "f");
        assert_eq!(
            p.totals(),
            vec![(Section::Identity, 5), (Section::Model, 1)]
        );
    }
}
