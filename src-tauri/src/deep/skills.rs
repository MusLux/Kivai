//! 技能存储层：发现、读写、草稿、历史、归档。
//!
//! ## 范围只有三处
//!
//! 项目目录下的 `.agents/skills/<目录>/SKILL.md`、`.kivai/skills/<目录>/SKILL.md`，
//! 以及应用数据目录下的 `skills/<目录>/SKILL.md`（全局技能）。三处都是**只读资料**，
//! 不是指令：技能不能改变权限档、确认规则或工具范围。
//!
//! 优先级：项目 `.agents` → 项目 `.kivai` → 全局。项目里同名技能存在时，全局那条
//! 标成 `shadowed`，模型看不到；同一层里同名但内容不同，标成 `ambiguous`，读取时
//! 明确报错，绝不替用户猜一个。
//!
//! ## 身份是「来源 + 目录名」，不是 frontmatter 里的 name
//!
//! 目录名是稳定的、路径安全的身份；frontmatter 的 `name` 只是显示名，可能和目录名
//! 不一致，也可能两条技能撞名。界面用 `(origin, dir_name)` 精确定位，模型按显示名
//! 读取时由 [`resolve_in`] 处理同名冲突。
//!
//! ## 点目录一律不扫
//!
//! `.drafts` / `.archive` / `.history` 都以点开头，扫描时直接跳过。归档目录里也有
//! `SKILL.md`，不跳过的话会被当成一条还在用的技能扫出来。
//!
//! ## 写盘
//!
//! 用户从界面发起的创建/保存/归档，保存前把旧版本抄进 `.history/`，覆盖写用
//! 临时文件 + rename；归档只移动目录，不删。模型唯一的写入口是 [`write_draft`]，
//! 只能写 `.drafts/`，采纳前不影响任何技能。

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

/// 技能正文文件名。
pub const SKILL_FILE: &str = "SKILL.md";
/// 目录名 / 显示名最多这么多字符。
pub const MAX_NAME_CHARS: usize = 64;
/// 描述最多这么多字符（新建、模型起草、用户编辑改描述时的校验上限）。
///
/// 2026-12-25 用户定：从 40 放宽到 200（Agent Skills 规范上限是 1024）。
/// 提示词索引不再跟它共用，另按 [`INDEX_DESCRIPTION_CHARS`] 裁剪。
pub const MAX_DESCRIPTION_CHARS: usize = 200;
/// 提示词索引里每条描述最多保留这么多字符。
///
/// 2026-12-25 用户定：50（原来和校验共用 40）。索引每轮都进 system prompt，
/// 存下来的描述可以写到 200 字，进索引只放前面这一段；模型要完整描述，
/// 用 `kivai_skill` 读技能时就能看到。
pub const INDEX_DESCRIPTION_CHARS: usize = 50;
/// 支持文件最多列这么多（只给名字，不读二进制）。
pub const MAX_SUPPORT_FILES: usize = 200;
/// 每条技能保留多少份历史。
pub const HISTORY_KEEP: usize = 10;
/// 草稿正文最多这么多字节。
pub const MAX_DRAFT_BYTES: usize = 64 * 1024;

const DRAFTS_DIR: &str = ".drafts";
pub(crate) const ARCHIVE_DIR: &str = ".archive";
/// 归档时顺手存一份状态快照（只有 `managed` 有意义）：`.state` 主体归档后会
/// 清掉，恢复项目自带技能时要靠它确认这条归档当初是用户授权托管的。
pub(crate) const ARCHIVE_STATE_FILE: &str = ".state.json";
const HISTORY_DIR: &str = ".history";
const META_FILE: &str = "meta.json";
const SUPPORT_DIRS: [&str; 3] = ["references", "templates", "assets"];

/// 进程内写盘代数。同一进程里刚写完，签名可能因为文件系统时间戳精度没变，
/// 用这个计数器兜底。跨进程的外部编辑仍然靠 mtime + size。
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn bump_generation() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// 技能属于项目还是全局。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Project,
    Global,
}

/// 技能从哪个目录来。`Global` 只和 [`Scope::Global`] 配对。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Agents,
    Kivai,
    Global,
}

impl Origin {
    pub fn scope(self) -> Scope {
        match self {
            Origin::Agents | Origin::Kivai => Scope::Project,
            Origin::Global => Scope::Global,
        }
    }

    /// Kivai 自己维护的来源：项目里的 `.kivai/skills` 和全局技能目录。
    ///
    /// `.agents/skills` 是项目自带的跨工具资产，不归 Kivai 管；用户逐条允许
    /// 托管之后，才由 [`managed_by`] 把那条条目算进 Kivai 的维护范围。
    pub fn is_kivai_owned(self) -> bool {
        matches!(self, Origin::Kivai | Origin::Global)
    }

    /// 项目自带的来源（`.agents/skills`）。默认只读。
    pub fn is_external(self) -> bool {
        self == Origin::Agents
    }
}

/// 这条技能现在归不归 Kivai 维护。
///
/// **唯一的判据**：Kivai 自己的两个来源始终归它管；项目自带技能只有用户
/// 在 `.state` 里逐条打开「允许 Kivai 维护」之后才算。扫描、技能维护、后台
/// 评审和写盘闸门都走这里，别在别处另写一套。
pub fn managed_by(origin: Origin, state: &crate::deep::skill_state::SkillState) -> bool {
    origin.is_kivai_owned() || state.managed
}

/// 写盘/归档/采纳/恢复这些会改技能的动作，必须过这一道。
///
/// 项目自带的 `.agents` 技能默认是用户的资产，Kivai 不碰；用户在技能编辑器里
/// 逐条打开「允许 Kivai 维护」之后，才允许这些管理动作落到它身上。
pub fn require_managed(roots: &Roots, origin: Origin, dir_name: &str) -> Result<(), String> {
    if origin.is_kivai_owned() {
        return Ok(());
    }
    dir_component(dir_name)?;
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录，不能操作项目技能。".to_string())?;
    let state = crate::deep::skill_state::read(&root, dir_name);
    if managed_by(origin, &state) {
        Ok(())
    } else {
        Err(
            "这是项目自带的技能（.agents），Kivai 默认不维护、也不改它。先在技能编辑器里点「允许 Kivai 维护」。"
                .to_string(),
        )
    }
}

/// 三处技能根。`project` 可以是项目目录，也可以是未分组会话的工作目录。
#[derive(Clone, Debug)]
pub struct Roots {
    project: Option<PathBuf>,
    global: PathBuf,
}

impl Roots {
    pub fn new(project: Option<PathBuf>, global: PathBuf) -> Self {
        Self { project, global }
    }

    pub fn project(&self) -> Option<&Path> {
        self.project.as_deref()
    }

    pub fn global(&self) -> &Path {
        &self.global
    }

    /// 某个来源对应的根目录。项目来源在没有项目目录时返回 `None`。
    pub fn origin_dir(&self, origin: Origin) -> Option<PathBuf> {
        match origin {
            Origin::Agents => self
                .project
                .as_ref()
                .map(|p| p.join(".agents").join("skills")),
            Origin::Kivai => self
                .project
                .as_ref()
                .map(|p| p.join(".kivai").join("skills")),
            Origin::Global => Some(self.global.clone()),
        }
    }

    /// 按优先级排好的根：项目 `.agents`、项目 `.kivai`、全局。
    pub fn origin_roots(&self) -> Vec<(Origin, PathBuf)> {
        let mut out = Vec::with_capacity(3);
        if let Some(dir) = self.origin_dir(Origin::Agents) {
            out.push((Origin::Agents, dir));
        }
        if let Some(dir) = self.origin_dir(Origin::Kivai) {
            out.push((Origin::Kivai, dir));
        }
        out.push((Origin::Global, self.global.clone()));
        out
    }
}

/// 一条扫描出来的技能。
#[derive(Clone, Debug)]
pub struct SkillEntry {
    /// 目录名，身份的一部分。
    pub dir_name: String,
    /// frontmatter 的 name，没有就退回目录名。
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
    pub scope: Scope,
    pub origin: Origin,
    /// 同一层里同名但内容不同。
    pub ambiguous: bool,
    /// 被项目里的同名技能盖住了（只可能是全局条目）。
    pub shadowed: bool,
    /// 同名的完全副本，只保留优先级最高的那条。
    pub duplicate: bool,
    /// 用户固定：技能维护不会把它标成过期或归档。
    pub pinned: bool,
    /// 用户锁定：模型不能写它（草稿也不能覆盖它）。
    pub locked: bool,
    /// 这条技能现在归不归 Kivai 维护。项目自带的 `.agents` 技能默认是
    /// `false`（只读）；用户逐条允许托管之后才是 `true`。
    pub managed: bool,
    /// 用户启用 / 停用。停用的技能还在目录里，但不进提示词索引、模型读不到
    /// 也调不到；只有托管技能能改这个值（见 `skill_state`）。
    pub enabled: bool,
    /// `SKILL.md` 内容的指纹，用来判断「同名但内容一样」。
    fingerprint: u64,
}

/// 给界面和提示词用的精简条目。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    pub dir_name: String,
    pub name: String,
    pub description: String,
    pub scope: Scope,
    pub origin: Origin,
    pub path: String,
    pub ambiguous: bool,
    pub shadowed: bool,
    /// 同名的完全副本；模型只看优先级最高的那条，但界面照常列出来。
    pub duplicate: bool,
    /// 用户固定（技能维护不动它）。
    pub pinned: bool,
    /// 用户锁定（模型不能写）。
    pub locked: bool,
    /// 归不归 Kivai 维护：项目自带的 `.agents` 技能默认只读。
    pub managed: bool,
    /// 用户启用 / 停用；停用的技能不进提示词索引，模型也读不到。
    pub enabled: bool,
}

impl From<&SkillEntry> for SkillSummary {
    fn from(entry: &SkillEntry) -> Self {
        Self {
            dir_name: entry.dir_name.clone(),
            name: entry.name.clone(),
            description: entry.description.clone(),
            scope: entry.scope,
            origin: entry.origin,
            path: entry.dir.display().to_string(),
            ambiguous: entry.ambiguous,
            shadowed: entry.shadowed,
            duplicate: entry.duplicate,
            pinned: entry.pinned,
            locked: entry.locked,
            managed: entry.managed,
            enabled: entry.enabled,
        }
    }
}

/// 提示词索引里的一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillIndexEntry {
    pub name: String,
    pub description: String,
    pub scope: Scope,
}

/// 支持文件（`references/` / `templates/` / `assets/`）。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportFile {
    /// 顶层目录：references / templates / assets。
    pub dir: String,
    /// 相对技能目录的路径，例如 `references/api.md`。
    pub path: String,
}

/// 一条技能的完整内容。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDetail {
    pub dir_name: String,
    pub name: String,
    pub description: String,
    /// 正文（frontmatter 之后的部分）。
    pub body: String,
    pub scope: Scope,
    pub origin: Origin,
    pub support: Vec<SupportFile>,
    pub ambiguous: bool,
    pub shadowed: bool,
    /// 用户固定（技能维护不动它）。
    pub pinned: bool,
    /// 用户锁定（模型不能写）。
    pub locked: bool,
    /// 归不归 Kivai 维护：项目自带的 `.agents` 技能默认只读。
    pub managed: bool,
    /// 用户启用 / 停用；停用的技能模型读不到。
    pub enabled: bool,
}

/// 一条待审核草稿。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSummary {
    pub dir_name: String,
    pub name: String,
    pub description: String,
    pub scope: Scope,
    pub origin: Origin,
    pub created_at: String,
    pub source: String,
    /// 同目录下已经有正式技能，采纳会覆盖它（旧版进归档）。
    pub target_exists: bool,
}

/// 草稿详情。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftDetail {
    pub dir_name: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub scope: Scope,
    pub origin: Origin,
    pub support: Vec<SupportFile>,
    pub created_at: String,
    pub source: String,
    pub target_exists: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct DraftMeta {
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    source: String,
    /// 后台评审写的草稿从哪来：会话 id、触发它的那条助手消息、这一轮用过哪些工具。
    /// 前台模型（`kivai_skill_draft`）和人工放进去的草稿没有这些字段，读的时候按
    /// `default` 解成空——老草稿的 `meta.json` 不用迁移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    tool_calls: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// 写草稿时一并落进 `meta.json` 的来源溯源。
///
/// 只有后台评审会带全套；`write_draft` 那条老路口（模型工具）只填 `source`。
#[derive(Clone, Debug, Default)]
pub struct DraftProvenance {
    pub source: String,
    pub session_id: Option<String>,
    pub message_id: Option<String>,
    pub tools: Vec<String>,
    pub tool_calls: usize,
}

/// 一条历史版本（保存前留下的旧 `SKILL.md`）。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    /// 文件名，例如 `20261116-153012-123.md`。读和恢复都拿它定位。
    pub file: String,
    /// 给人看的时间，例如 `2026-11-16 15:30:12`。
    pub saved_at: String,
    pub size: u64,
}

/// 按显示名找不到技能时错误文本的开头。
///
/// 主对话用它从工具轨迹里认出「模型按项目说明找的技能不存在」，再把项目文档
/// 可能写错这件事告诉用户（见 `project_memory::missing_skill_hint`）。
pub const NOT_FOUND_PREFIX: &str = "没有叫「";

/// 按显示名找技能时可能出现的两种失败。
#[derive(Debug)]
pub enum LookupError {
    NotFound { name: String },
    Ambiguous { name: String, paths: Vec<PathBuf> },
}

impl LookupError {
    pub fn message(&self) -> String {
        match self {
            LookupError::NotFound { name } => {
                format!("{NOT_FOUND_PREFIX}{name}」的技能。")
            }
            LookupError::Ambiguous { name, paths } => {
                let mut out = format!(
                    "「{name}」有多个同名技能，内容还不一样，没法替你挑一个：\n"
                );
                for path in paths {
                    out.push_str(&format!("- {}\n", path.display()));
                }
                out.push_str(
                    "请让用户先处理冲突：改掉其中一个的目录名或 frontmatter 里的 name。",
                );
                out
            }
        }
    }
}

/// 扫描三处根目录，返回全部技能目录（包括被覆盖、重复和冲突的）。
pub fn scan(roots: &Roots) -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    for (origin, dir) in roots.origin_roots() {
        scan_origin(&dir, origin, &mut entries);
    }
    annotate(&mut entries);
    sort_entries(&mut entries);
    entries
}

/// 扫描单个项目的技能（`.agents` + `.kivai`）。
///
/// 同名标注只在这个项目内部做：不同项目里的同名技能互不相干，不能把它们放在
/// 一起判成冲突（管理侧栏现在会同时列出所有在建项目）。
pub fn scan_project(project: &Path) -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    scan_origin(
        &project.join(".agents").join("skills"),
        Origin::Agents,
        &mut entries,
    );
    scan_origin(
        &project.join(".kivai").join("skills"),
        Origin::Kivai,
        &mut entries,
    );
    annotate(&mut entries);
    sort_entries(&mut entries);
    entries
}

/// 扫描全局技能。`project_names` 是所有在建项目里**启用中**的技能显示名
/// （小写）：只要有一个项目里有同名技能，全局这条就照旧标成 `shadowed`。
/// 停用的项目技能不算——模型实际读到的就是全局那一份。
pub fn scan_global(global: &Path, project_names: &HashSet<String>) -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    scan_origin(global, Origin::Global, &mut entries);
    annotate(&mut entries);
    for entry in &mut entries {
        if project_names.contains(&entry.name.to_lowercase()) {
            entry.shadowed = true;
        }
    }
    sort_entries(&mut entries);
    entries
}

/// 扫描只需要 frontmatter：先读开头一段，正文很大时不用整份塞进内存。
///
/// 非 UTF-8 按替换字符兜底——中文 Windows 上手写/别的工具导出的 `SKILL.md`
/// 可能是 GBK；宁可显示一条描述带乱码的技能，也别让它整条从列表里消失。
const SKILL_HEAD_BYTES: usize = 16 * 1024;

fn read_skill_text(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut bytes = Vec::with_capacity(SKILL_HEAD_BYTES);
    file.take(SKILL_HEAD_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if len as usize > SKILL_HEAD_BYTES {
        let head = String::from_utf8_lossy(&bytes).into_owned();
        if !split_frontmatter(&head).0.is_empty() {
            return Some(head);
        }
        // 极端的超长 frontmatter：窗口里没闭合，退回整份读。
        let all = std::fs::read(path).ok()?;
        return Some(String::from_utf8_lossy(&all).into_owned());
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn scan_origin(dir: &Path, origin: Origin, entries: &mut Vec<SkillEntry>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for item in read.flatten() {
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let dir_name = item.file_name().to_string_lossy().to_string();
        // `.drafts` / `.archive` / `.history` 和别的隐藏目录都不算技能。
        if dir_name.starts_with('.') {
            continue;
        }
        let skill_dir = item.path();
        let Some(raw) = read_skill_text(&skill_dir.join(SKILL_FILE)) else {
            continue;
        };
        let (name, description) = frontmatter(&raw, &dir_name);
        let state = crate::deep::skill_state::read(dir, &dir_name);
        entries.push(SkillEntry {
            dir_name,
            name,
            description,
            dir: skill_dir,
            scope: origin.scope(),
            origin,
            ambiguous: false,
            shadowed: false,
            duplicate: false,
            pinned: state.pinned,
            locked: state.locked,
            managed: managed_by(origin, &state),
            enabled: state.enabled,
            fingerprint: hash_bytes(raw.as_bytes()),
        });
    }
}

fn sort_entries(entries: &mut [SkillEntry]) {
    entries.sort_by(|a, b| {
        scope_rank(a.scope)
            .cmp(&scope_rank(b.scope))
            .then_with(|| origin_rank(a.origin).cmp(&origin_rank(b.origin)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.dir_name.cmp(&b.dir_name))
    });
}

fn scope_rank(scope: Scope) -> u8 {
    match scope {
        Scope::Project => 0,
        Scope::Global => 1,
    }
}

fn origin_rank(origin: Origin) -> u8 {
    match origin {
        Origin::Agents => 0,
        Origin::Kivai => 1,
        Origin::Global => 2,
    }
}

/// 给同名条目打标记：项目内冲突、全局被覆盖、完全副本。
fn annotate(entries: &mut [SkillEntry]) {
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        // 停用的技能等于不在场：它不该盖住同名的全局技能，也不该把谁标成
        // 同名冲突。界面仍然列出它（灰显），但生效范围和模型视野里没有它。
        if !entry.enabled {
            continue;
        }
        // 和 `index_entries` / `resolve_in` 一样按小写归组：`Deploy` 和 `deploy`
        // 对模型就是同一个名字，不能一边去重、一边又不认它们是同名。
        by_name
            .entry(entry.name.to_lowercase())
            .or_default()
            .push(index);
    }

    for (_, indexes) in by_name {
        let project: Vec<usize> = indexes
            .iter()
            .copied()
            .filter(|&i| entries[i].scope == Scope::Project)
            .collect();
        let global: Vec<usize> = indexes
            .iter()
            .copied()
            .filter(|&i| entries[i].scope == Scope::Global)
            .collect();

        if project.len() > 1 {
            let first = entries[project[0]].fingerprint;
            if project
                .iter()
                .all(|&i| entries[i].fingerprint == first)
            {
                for &i in &project[1..] {
                    entries[i].duplicate = true;
                }
            } else {
                for &i in &project {
                    entries[i].ambiguous = true;
                }
            }
        }

        if !project.is_empty() {
            // 项目里只要有同名技能，全局那条就不进模型视野。
            for &i in &global {
                entries[i].shadowed = true;
            }
        } else if global.len() > 1 {
            let first = entries[global[0]].fingerprint;
            if global.iter().all(|&i| entries[i].fingerprint == first) {
                for &i in &global[1..] {
                    entries[i].duplicate = true;
                }
            } else {
                for &i in &global {
                    entries[i].ambiguous = true;
                }
            }
        }
    }
}

/// 提示词索引：每个显示名一行，项目在前、全局在后；被覆盖和重复的跳过。
///
/// `max_entries` 是用户配置的上限（见 [`crate::deep::skill_index`]）：只影响提示词
/// 里这份清单，`list` / `search` 仍然看得到全部技能。
///
/// `skip_agents` 打开时跳过项目自带的 `.agents/skills`——项目自己带了技能目录/
/// 说明文件（如 `AGENT_GUIDE.md`）时，不再把同一批技能列一遍。`.kivai/skills`
/// 和全局技能不受影响；被 `.agents` 盖住的全局条目本来也读不到，照旧不列。
pub fn index_entries(
    entries: &[SkillEntry],
    max_entries: usize,
    skip_agents: bool,
) -> Vec<SkillIndexEntry> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in entries {
        if out.len() >= max_entries {
            break;
        }
        // 停用的技能和归档一样，不进提示词的那份清单，也不占条数上限。
        if !entry.enabled || entry.shadowed || entry.duplicate {
            continue;
        }
        if skip_agents && entry.origin == Origin::Agents {
            continue;
        }
        let key = entry.name.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let mut description = clip(&entry.description, INDEX_DESCRIPTION_CHARS);
        if entry.ambiguous {
            description = clip(&format!("{description}（同名冲突）"), INDEX_DESCRIPTION_CHARS);
        }
        out.push(SkillIndexEntry {
            name: entry.name.clone(),
            description,
            scope: entry.scope,
        });
    }
    out
}

/// 按显示名（或目录名）解析一条技能。同名同内容取优先级最高的一条；
/// 同名不同内容直接报错。
pub fn resolve_in(entries: &[SkillEntry], name: &str) -> Result<SkillEntry, LookupError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(LookupError::NotFound {
            name: name.to_string(),
        });
    }

    let visible: Vec<&SkillEntry> = entries
        .iter()
        .filter(|entry| !entry.shadowed && !entry.duplicate)
        .collect();

    let mut matches: Vec<&SkillEntry> = visible
        .iter()
        .copied()
        .filter(|entry| entry.name == name || entry.dir_name == name)
        .collect();
    if matches.is_empty() {
        let lower = name.to_lowercase();
        matches = visible
            .iter()
            .copied()
            .filter(|entry| {
                entry.name.to_lowercase() == lower || entry.dir_name.to_lowercase() == lower
            })
            .collect();
    }

    match matches.len() {
        0 => Err(LookupError::NotFound {
            name: name.to_string(),
        }),
        1 => Ok(matches[0].clone()),
        _ => {
            let first = matches[0].fingerprint;
            if matches.iter().all(|entry| entry.fingerprint == first) {
                Ok(matches[0].clone())
            } else {
                Err(LookupError::Ambiguous {
                    name: name.to_string(),
                    paths: matches.iter().map(|entry| entry.dir.clone()).collect(),
                })
            }
        }
    }
}

/// 精确按来源 + 目录名找一条，给界面用。
pub fn find_exact(entries: &[SkillEntry], origin: Origin, dir_name: &str) -> Option<SkillEntry> {
    entries
        .iter()
        .find(|entry| entry.origin == origin && entry.dir_name == dir_name)
        .cloned()
}

/// 读一条技能的详细内容。
pub fn read_detail(entry: &SkillEntry) -> Result<SkillDetail, String> {
    let raw = std::fs::read_to_string(entry.dir.join(SKILL_FILE))
        .map_err(|error| format!("读技能失败：{error}"))?;
    let (_, body) = split_frontmatter(&raw);
    Ok(SkillDetail {
        dir_name: entry.dir_name.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        body,
        scope: entry.scope,
        origin: entry.origin,
        support: support_files(&entry.dir),
        ambiguous: entry.ambiguous,
        shadowed: entry.shadowed,
        pinned: entry.pinned,
        locked: entry.locked,
        managed: entry.managed,
        enabled: entry.enabled,
    })
}

/// 列支持文件。只给路径，不读内容。
pub fn support_files(skill_dir: &Path) -> Vec<SupportFile> {
    let mut out = Vec::new();
    for dir in SUPPORT_DIRS {
        let base = skill_dir.join(dir);
        if !base.is_dir() {
            continue;
        }
        walk_support(&base, dir, &mut out, 0);
        if out.len() >= MAX_SUPPORT_FILES {
            break;
        }
    }
    out.truncate(MAX_SUPPORT_FILES);
    out
}

fn walk_support(base: &Path, prefix: &str, out: &mut Vec<SupportFile>, depth: usize) {
    if depth > 3 || out.len() >= MAX_SUPPORT_FILES {
        return;
    }
    let Ok(read) = std::fs::read_dir(base) else {
        return;
    };
    let mut items: Vec<_> = read.flatten().collect();
    items.sort_by_key(|item| item.file_name());
    for item in items {
        if out.len() >= MAX_SUPPORT_FILES {
            return;
        }
        let name = item.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_support(
                &item.path(),
                &format!("{prefix}/{name}"),
                out,
                depth + 1,
            );
        } else if file_type.is_file() {
            out.push(SupportFile {
                dir: prefix.to_string(),
                path: format!("{prefix}/{name}"),
            });
        }
    }
}

/// 新建一条技能。目录名就是身份，也写进 frontmatter 的 name。
///
/// 用户 2026-12-11 定：技能左栏重新给了「新建技能」入口（导入图标旁的 `＋`），
/// 所以这里从测试原语变成正式命令；只允许 Kivai 自己的两个来源
/// （项目 `.kivai/skills` 和全局技能根），`.agents` 仍然不给建。
pub fn create(
    roots: &Roots,
    origin: Origin,
    name: &str,
    description: &str,
    body: &str,
) -> Result<SkillDetail, String> {
    let name = name.trim();
    validate_name(name)?;
    validate_description(description)?;
    // 和保存同一条上限：正文只在模型 `kivai_skill` 读取时进来，64 KB 足够。
    if body.len() > MAX_DRAFT_BYTES {
        return Err(format!(
            "技能正文最多 {MAX_DRAFT_BYTES} 字节，现在有 {} 字节。",
            body.len()
        ));
    }
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录，不能建项目技能。".to_string())?;
    let dir = root.join(name);
    if dir.exists() {
        return Err(format!("「{name}」已经存在了。"));
    }
    std::fs::create_dir_all(&dir).map_err(|error| format!("建目录失败：{error}"))?;
    let raw = render_new(name, description.trim(), body);
    write_atomic(&dir.join(SKILL_FILE), raw.as_bytes())
        .map_err(|error| format!("写技能失败：{error}"))?;
    bump_generation();

    let state = crate::deep::skill_state::read(&root, name);
    let entry = SkillEntry {
        dir_name: name.to_string(),
        name: name.to_string(),
        description: description.trim().to_string(),
        dir,
        scope: origin.scope(),
        origin,
        ambiguous: false,
        shadowed: false,
        duplicate: false,
        enabled: state.enabled,
        pinned: state.pinned,
        locked: state.locked,
        managed: managed_by(origin, &state),
        fingerprint: hash_bytes(raw.as_bytes()),
    };
    read_detail(&entry)
}

/// 保存已有技能。保留 frontmatter 里本层不认识的字段。
pub fn save(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
    description: &str,
    body: &str,
) -> Result<SkillDetail, String> {
    save_named(roots, origin, dir_name, description, body, None)
}

/// 和 [`save`] 同一条写盘路径；`name` 是改名后的显示名（`None` = 沿用原值）。
///
/// 改名/换作用域先由 [`relocate`] 把目录搬到位，再调这里写内容——这样历史快照
/// 落进的是目标根的历史目录，而不是已经搬空的旧目录。
pub fn save_named(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
    description: &str,
    body: &str,
    name: Option<&str>,
) -> Result<SkillDetail, String> {
    if body.len() > MAX_DRAFT_BYTES {
        return Err(format!(
            "技能正文最多 {MAX_DRAFT_BYTES} 字节，现在有 {} 字节。",
            body.len()
        ));
    }
    require_managed(roots, origin, dir_name)?;
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录，不能改项目技能。".to_string())?;
    let dir = checked_dir(&root, dir_name)?;
    if !dir.join(SKILL_FILE).is_file() {
        return Err(format!("没有叫「{dir_name}」的技能。"));
    }

    let old_raw = std::fs::read_to_string(dir.join(SKILL_FILE))
        .map_err(|error| format!("读技能失败：{error}"))?;
    // 描述没改就不卡长度：已有的超长描述原样留存，只改正文/名字/作用域照常保存。
    let (_, existing_description) = frontmatter(&old_raw, dir_name);
    validate_description_edited(description, &existing_description)?;
    snapshot_history(&root, dir_name, &old_raw);
    let raw = rewrite(&old_raw, dir_name, name, description.trim(), body);
    write_atomic(&dir.join(SKILL_FILE), raw.as_bytes())
        .map_err(|error| format!("写技能失败：{error}"))?;
    bump_generation();

    let (name, parsed_description) = frontmatter(&raw, dir_name);
    let state = crate::deep::skill_state::read(&root, dir_name);
    let entry = SkillEntry {
        dir_name: dir_name.to_string(),
        name,
        description: parsed_description,
        dir,
        scope: origin.scope(),
        origin,
        ambiguous: false,
        shadowed: false,
        duplicate: false,
        enabled: state.enabled,
        pinned: state.pinned,
        locked: state.locked,
        managed: managed_by(origin, &state),
        fingerprint: hash_bytes(raw.as_bytes()),
    };
    read_detail(&entry)
}

/// 把一条技能搬到另一个根（或只改名）。只给 `.kivai` / 全局技能用。
///
/// 搬的是三样东西：技能目录、`.history/<目录>`、`.state/<目录>.json`。历史版本和
/// 使用账本都按目录名存，不一起搬就会和技能对不上。目标位置已有同名技能时拒绝；
/// 项目根里还要看 `.agents` 是否已有同名，否则会凭空制造同名冲突。
pub fn relocate(
    source: &Roots,
    origin: Origin,
    dir_name: &str,
    target: &Roots,
    target_origin: Origin,
    new_name: &str,
) -> Result<(), String> {
    if origin.is_external() || target_origin.is_external() {
        return Err("项目自带的技能（.agents）不能改名或换作用域。".to_string());
    }
    if !origin.is_kivai_owned() || !target_origin.is_kivai_owned() {
        return Err("不支持的技能迁移。".to_string());
    }
    dir_component(dir_name)?;
    let new_name = new_name.trim();
    validate_name(new_name)?;
    let source_root = origin
        .root(source)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    let target_root = target_origin
        .root(target)
        .ok_or_else(|| "没有目标项目目录。".to_string())?;
    let src_dir = checked_dir(&source_root, dir_name)?;
    if !src_dir.join(SKILL_FILE).is_file() {
        return Err(format!("没有叫「{dir_name}」的技能。"));
    }
    let dst_dir = target_root.join(new_name);

    // 大小写改名时 `exists()` 也会为真：那是同一个目录，不算撞名。
    let same = same_path(&src_dir, &dst_dir);
    if dst_dir.exists() && !same {
        return Err(format!("目标位置已经有叫「{new_name}」的技能。"));
    }
    // 项目里的 `.agents` 和 `.kivai` 同属「项目」这一层：改到一个已有 `.agents`
    // 技能的名字会制造同名冲突，直接拒绝。
    if target_origin == Origin::Kivai && !same {
        if let Some(agents_root) = target.origin_dir(Origin::Agents) {
            if agents_root.join(new_name).join(SKILL_FILE).is_file() {
                return Err(format!(
                    "项目里已经有同名的自带技能（.agents）「{new_name}」，换一个名字。"
                ));
            }
        }
    }

    if !same {
        move_dir(&src_dir, &dst_dir).map_err(|error| format!("移动技能失败：{error}"))?;
    }

    // 历史版本：`<根>/.history/<目录>`。目标已经有同名历史时合并过去，别丢旧版。
    let src_history = source_root.join(HISTORY_DIR).join(dir_name);
    let dst_history = target_root.join(HISTORY_DIR).join(new_name);
    if src_history.is_dir() && !same_path(&src_history, &dst_history) {
        if dst_history.exists() {
            merge_dir(&src_history, &dst_history)
                .map_err(|error| format!("搬历史版本失败：{error}"))?;
        } else {
            move_dir(&src_history, &dst_history)
                .map_err(|error| format!("搬历史版本失败：{error}"))?;
        }
    }

    // 使用账本 / 固定 / 锁定 / 托管标记跟着目录走。
    crate::deep::skill_state::relocate(&source_root, dir_name, &target_root, new_name)?;
    bump_generation();
    Ok(())
}

/// 两个路径是不是同一个东西（大小写不同的同一目录也算）。
fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// 移动目录。`rename` 失败时先处理 Windows 的大小写改名，再退化成复制 + 删除
/// （项目根和全局根可能不在同一个盘）。
///
/// 退化还兜住 Windows 的一个脾气：目录里有文件被别的程序开着句柄（带
/// `FILE_SHARE_DELETE`）时，改名父目录报「拒绝访问 (os error 5)」，但复制 + 删除
/// 能成功。归档、恢复、采纳都走这里，别直接 `std::fs::rename`。
pub(crate) fn move_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src == dst {
        return Ok(());
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(error) => {
            if same_path(src, dst) {
                // 大小写改名：Windows 会把目标当成「已存在」，先挪到临时名。
                let parent = src.parent().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "没有父目录")
                })?;
                let tmp = parent.join(format!(".tmp-move-{}", uuid::Uuid::new_v4()));
                std::fs::rename(src, &tmp)?;
                return std::fs::rename(&tmp, dst).map_err(|second| {
                    let _ = std::fs::rename(&tmp, src);
                    second
                });
            }
            if let Err(copy_error) = copy_dir(src, dst) {
                let _ = std::fs::remove_dir_all(dst);
                return Err(if copy_error.kind() == std::io::ErrorKind::PermissionDenied {
                    error
                } else {
                    copy_error
                });
            }
            std::fs::remove_dir_all(src)
        }
    }
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(src, dst)?;
            std::fs::remove_file(src)
        }
    }
}

/// 把 `src` 目录里的内容并进 `dst`（两边都有同名文件时另起名字，不覆盖旧历史）。
fn merge_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let mut to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            merge_dir(&entry.path(), &to)?;
            continue;
        }
        if to.exists() {
            let stem = entry.file_name().to_string_lossy().to_string();
            let mut n = 1;
            while to.exists() {
                to = dst.join(format!("{stem}.{n}"));
                n += 1;
            }
        }
        move_file(&entry.path(), &to)?;
    }
    let _ = std::fs::remove_dir(src);
    Ok(())
}

/// 历史文件名的固定形状：`YYYYMMDD-HHMMSS-mmm.md`。只认这种名字，别的一律忽略
/// 或拒绝——`file` 从 IPC 进来，不能靠「拼出来应该没事」来守路径。
fn history_stem(file: &str) -> Option<&str> {
    let stem = file.strip_suffix(".md")?;
    (stem.len() >= 15 && stem.chars().all(|c| c.is_ascii_digit() || c == '-')).then_some(stem)
}

fn history_label(stem: &str) -> String {
    // 前 15 位是 YYYYMMDD-HHMMSS，毫秒对界面没意义。
    let head = stem.get(..15).unwrap_or(stem);
    chrono::NaiveDateTime::parse_from_str(head, "%Y%m%d-%H%M%S")
        .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|_| stem.to_string())
}

/// 技能目录名必须是单独一层，不能借它跳出技能根。
fn dir_component(dir_name: &str) -> Result<(), String> {
    if dir_name.is_empty()
        || dir_name.starts_with('.')
        || dir_name.contains(['/', '\\', ':'])
    {
        return Err("技能目录名不合法。".to_string());
    }
    // 再按 Windows 的路径前缀规则收一次：`C:foo` 这种带前缀但没有根的名字会
    // 让 `join` 换掉整个父路径，光看分隔符看不出来。
    let mut parts = Path::new(dir_name).components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err("技能目录名不合法。".to_string()),
    }
}

/// 校验目录名，并把**已经存在**的那一层 canonicalize 后确认还在 `base` 里。
/// 不存在的目录原样返回，由调用方给出「没有这个技能/草稿」之类的错误。
///
/// 管理命令的 `name` 从 IPC 进来，不能只靠「拼出来应该没事」来守路径。
fn checked_dir(base: &Path, dir_name: &str) -> Result<PathBuf, String> {
    dir_component(dir_name)?;
    let dir = base.join(dir_name);
    if !dir.exists() {
        return Ok(dir);
    }
    let base_real = std::fs::canonicalize(base)
        .map_err(|error| format!("解析技能目录失败：{error}"))?;
    let dir_real = std::fs::canonicalize(&dir)
        .map_err(|error| format!("解析技能目录失败：{error}"))?;
    if !dir_real.starts_with(&base_real) {
        return Err("技能目录不在技能根内，拒绝操作。".to_string());
    }
    Ok(dir)
}

fn history_dir(roots: &Roots, origin: Origin, dir_name: &str) -> Result<PathBuf, String> {
    dir_component(dir_name)?;
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    Ok(root.join(HISTORY_DIR).join(dir_name))
}

/// 列一条技能的历史版本，按时间从新到旧。没有历史就给空表，不算错。
pub fn history(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
) -> Result<Vec<HistoryEntry>, String> {
    let dir = history_dir(roots, origin, dir_name)?;
    let Ok(read) = std::fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut out: Vec<HistoryEntry> = read
        .flatten()
        .filter_map(|item| {
            let name = item.file_name().to_string_lossy().to_string();
            let saved_at = history_label(history_stem(&name)?);
            if !item.file_type().ok()?.is_file() {
                return None;
            }
            Some(HistoryEntry {
                file: name,
                saved_at,
                size: item.metadata().ok().map(|meta| meta.len()).unwrap_or(0),
            })
        })
        .collect();
    out.sort_by(|a, b| b.file.cmp(&a.file));
    Ok(out)
}

/// 读一份历史快照的原文。只读，不改任何东西。
pub fn read_history(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
    file: &str,
) -> Result<String, String> {
    let dir = history_dir(roots, origin, dir_name)?;
    if history_stem(file).is_none() {
        return Err("历史文件名不合法。".to_string());
    }
    let path = dir.join(file);
    if !path.is_file() {
        return Err("这个历史版本不在了。".to_string());
    }
    std::fs::read_to_string(&path).map_err(|error| format!("读历史版本失败：{error}"))
}

/// 把当前版本恢复到某一份历史快照。
///
/// 先把**现在**的 `SKILL.md` 再存一份历史（所以恢复本身也可回退），然后把快照
/// 原样写回去。写的是整份文件，不只是描述和正文——这才是「回到那一版」。
pub fn restore_history(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
    file: &str,
) -> Result<SkillDetail, String> {
    require_managed(roots, origin, dir_name)?;
    dir_component(dir_name)?;
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    let dir = root.join(dir_name);
    if !dir.join(SKILL_FILE).is_file() {
        return Err(format!("没有叫「{dir_name}」的技能。"));
    }
    let history_dir = root.join(HISTORY_DIR).join(dir_name);
    if history_stem(file).is_none() {
        return Err("历史文件名不合法。".to_string());
    }
    let snapshot = history_dir.join(file);
    if !snapshot.is_file() {
        return Err("这个历史版本不在了。".to_string());
    }
    let restored = std::fs::read_to_string(&snapshot)
        .map_err(|error| format!("读历史版本失败：{error}"))?;
    let current = std::fs::read_to_string(dir.join(SKILL_FILE))
        .map_err(|error| format!("读技能失败：{error}"))?;
    snapshot_history(&root, dir_name, &current);
    write_atomic(&dir.join(SKILL_FILE), restored.as_bytes())
        .map_err(|error| format!("恢复历史版本失败：{error}"))?;
    bump_generation();

    let (name, description) = frontmatter(&restored, dir_name);
    let state = crate::deep::skill_state::read(&root, dir_name);
    let entry = SkillEntry {
        dir_name: dir_name.to_string(),
        name,
        description,
        dir,
        scope: origin.scope(),
        origin,
        ambiguous: false,
        shadowed: false,
        duplicate: false,
        enabled: state.enabled,
        pinned: state.pinned,
        locked: state.locked,
        managed: managed_by(origin, &state),
        fingerprint: hash_bytes(restored.as_bytes()),
    };
    read_detail(&entry)
}

/// 归档：整个目录移到 `.archive/<目录名>-<时间>/`，不删。
pub fn archive(roots: &Roots, origin: Origin, dir_name: &str) -> Result<(), String> {
    require_managed(roots, origin, dir_name)?;
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录，不能归档项目技能。".to_string())?;
    let dir = checked_dir(&root, dir_name)?;
    if !dir.is_dir() {
        return Err(format!("没有叫「{dir_name}」的技能。"));
    }
    archive_dir(&root, dir_name)?;
    // 归档后这条技能的使用账本/固定/锁定没意义了；恢复回来重新起算。
    crate::deep::skill_state::clear(&root, dir_name);
    bump_generation();
    Ok(())
}

/// 把一个技能目录移进 `.archive/<目录名>-<时间>/`。技能维护也走这里。
pub(crate) fn archive_dir(root: &Path, dir_name: &str) -> Result<PathBuf, String> {
    let archive = root.join(ARCHIVE_DIR);
    std::fs::create_dir_all(&archive).map_err(|error| format!("建归档目录失败：{error}"))?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut dest = archive.join(format!("{dir_name}-{stamp}"));
    let mut suffix = 2;
    while dest.exists() {
        dest = archive.join(format!("{dir_name}-{stamp}-{suffix}"));
        suffix += 1;
    }
    move_dir(&root.join(dir_name), &dest).map_err(|error| format!("归档失败：{error}"))?;
    // 托管是用户对这条技能的长期决定，不能随旧版一起消失：恢复时要据此判断
    // 这条项目自带技能的归档是不是 Kivai 在授权下产生的。写不进去就算了，
    // 代价只是恢复被拒，不会误改用户的资产。
    let state = crate::deep::skill_state::read(root, dir_name);
    if state.managed {
        if let Ok(raw) = serde_json::to_vec(&state) {
            let _ = std::fs::write(dest.join(ARCHIVE_STATE_FILE), raw);
        }
    }
    Ok(dest)
}

/// 列草稿。按创建时间倒序。
pub fn drafts(roots: &Roots) -> Vec<DraftSummary> {
    let mut out = Vec::new();
    for (origin, root) in roots.origin_roots() {
        collect_drafts(&root, origin, &mut out);
    }
    sort_drafts(&mut out);
    out
}

/// 列单个项目的草稿（`.agents` + `.kivai`）。
pub fn drafts_project(project: &Path) -> Vec<DraftSummary> {
    let mut out = Vec::new();
    collect_drafts(
        &project.join(".agents").join("skills"),
        Origin::Agents,
        &mut out,
    );
    collect_drafts(
        &project.join(".kivai").join("skills"),
        Origin::Kivai,
        &mut out,
    );
    sort_drafts(&mut out);
    out
}

/// 列全局草稿。
pub fn drafts_global(global: &Path) -> Vec<DraftSummary> {
    let mut out = Vec::new();
    collect_drafts(global, Origin::Global, &mut out);
    sort_drafts(&mut out);
    out
}

fn collect_drafts(root: &Path, origin: Origin, out: &mut Vec<DraftSummary>) {
    let drafts_dir = root.join(DRAFTS_DIR);
    let Ok(read) = std::fs::read_dir(&drafts_dir) else {
        return;
    };
    for item in read.flatten() {
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let dir_name = item.file_name().to_string_lossy().to_string();
        if dir_name.starts_with('.') {
            continue;
        }
        let dir = item.path();
        let Ok(raw) = std::fs::read_to_string(dir.join(SKILL_FILE)) else {
            continue;
        };
        let (name, description) = frontmatter(&raw, &dir_name);
        let meta = read_meta(&dir);
        out.push(DraftSummary {
            dir_name: dir_name.clone(),
            name,
            description,
            scope: origin.scope(),
            origin,
            created_at: meta.created_at,
            source: meta.source,
            target_exists: root.join(&dir_name).is_dir(),
        });
    }
}

fn sort_drafts(out: &mut [DraftSummary]) {
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// 读一条草稿。
pub fn read_draft(roots: &Roots, origin: Origin, dir_name: &str) -> Result<DraftDetail, String> {
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    let dir = checked_dir(&root.join(DRAFTS_DIR), dir_name)?;
    let raw = std::fs::read_to_string(dir.join(SKILL_FILE))
        .map_err(|error| format!("读草稿失败：{error}"))?;
    let (name, description) = frontmatter(&raw, dir_name);
    let (_, body) = split_frontmatter(&raw);
    let meta = read_meta(&dir);
    Ok(DraftDetail {
        dir_name: dir_name.to_string(),
        name,
        description,
        body,
        scope: origin.scope(),
        origin,
        support: support_files(&dir),
        created_at: meta.created_at,
        source: meta.source,
        target_exists: root.join(dir_name).is_dir(),
    })
}

/// 某条草稿落在哪个目录：`<根>/.drafts/<目录>`。
///
/// 工具层用它在确认框里报路径，不自己拼 `.drafts`（那是存储层的私事）。
pub fn draft_dir(roots: &Roots, origin: Origin, dir_name: &str) -> Option<PathBuf> {
    dir_component(dir_name).ok()?;
    roots
        .origin_dir(origin)
        .map(|root| root.join(DRAFTS_DIR).join(dir_name))
}

/// 校验并渲染一份草稿，但**不写盘**。返回的就是会落盘的整份 SKILL.md。
///
/// 模型工具的确认框用它摆内容，保证「用户看到的」和 `write_draft` 真正写下去的
/// 是同一份计算——分开拼的话，两边迟早分家。
pub fn preview_draft(name: &str, description: &str, body: &str) -> Result<String, String> {
    preview_draft_named(name, name, description, body)
}

/// 更新现有技能时用：目录名沿用原来的，显示名保留原文（两者可能不一样）。
pub fn preview_update_draft(
    dir_name: &str,
    display_name: &str,
    description: &str,
    body: &str,
) -> Result<String, String> {
    preview_draft_named(dir_name, display_name, description, body)
}

fn preview_draft_named(
    dir_name: &str,
    display_name: &str,
    description: &str,
    body: &str,
) -> Result<String, String> {
    let dir_name = dir_name.trim();
    let display_name = display_name.trim();
    validate_name(dir_name)?;
    validate_name(display_name)?;
    validate_description(description)?;
    validate_draft_body(body)?;
    Ok(render_new(display_name, description.trim(), body))
}

/// 用户改已有草稿时用：名字按新名字落盘；描述没改就不卡长度（和 [`save_named`]
/// 同一条规则），老草稿带着超长描述也能只改正文/作用域。
fn preview_draft_edited(
    name: &str,
    description: &str,
    body: &str,
    existing_description: &str,
) -> Result<String, String> {
    let name = name.trim();
    validate_name(name)?;
    validate_description_edited(description, existing_description)?;
    validate_draft_body(body)?;
    Ok(render_new(name, description.trim(), body))
}

fn validate_draft_body(body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err("技能正文不能为空。".to_string());
    }
    if body.len() > MAX_DRAFT_BYTES {
        return Err(format!(
            "技能正文最多 {MAX_DRAFT_BYTES} 字节，现在有 {} 字节。",
            body.len()
        ));
    }
    Ok(())
}

/// 写一条待审核草稿（模型唯一的写入口）。
///
/// 只落 `<根>/.drafts/<目录>/SKILL.md` + `meta.json`：不进提示词索引，模型自己
/// 也读不到草稿，必须等用户在界面里采纳。同名草稿已经存在时覆盖内容，保留最早
/// 的创建时间。
pub fn write_draft(
    roots: &Roots,
    origin: Origin,
    name: &str,
    description: &str,
    body: &str,
    source: &str,
) -> Result<DraftDetail, String> {
    write_draft_with(
        roots,
        origin,
        name,
        description,
        body,
        &DraftProvenance {
            source: source.trim().to_string(),
            ..Default::default()
        },
    )
}

/// 和 [`write_draft`] 同一条写盘路径，只是多带一份来源溯源。
///
/// 后台评审没有用户在场确认，所以它写草稿时把「哪个会话、哪条消息、用了哪些工具」
/// 记在 `meta.json` 里——用户审核时能看出这份草稿是从哪一轮长出来的。
pub fn write_draft_with(
    roots: &Roots,
    origin: Origin,
    name: &str,
    description: &str,
    body: &str,
    provenance: &DraftProvenance,
) -> Result<DraftDetail, String> {
    let name = name.trim();
    let raw = preview_draft(name, description, body)?;
    // 敏感信息和重复技能的最后一道：工具在弹确认框之前已经问过同一处，这里再走
    // 一次是为了让后台评审（没有确认框）和以后别的调用方也绕不过去。
    crate::deep::skill_guard::check(roots, name, description.trim(), body)?;
    write_rendered_draft(roots, origin, name, raw, provenance)
}

/// 写一份「更新现有技能」的草稿：目录名沿用原技能，显示名保留原文。
///
/// 只有后台评审用：它在轨迹里看出既有技能该补一段，写一份同名草稿等用户审。
/// 采纳走的还是 [`accept_draft`]（旧版进归档），所以它**仍然不改生效技能**。
pub fn write_update_draft_with(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
    display_name: &str,
    description: &str,
    body: &str,
    provenance: &DraftProvenance,
) -> Result<DraftDetail, String> {
    let dir_name = dir_name.trim();
    let raw = preview_update_draft(dir_name, display_name, description, body)?;
    // 查重时传目录名：同名技能就是「更新这一条」，不应该被当成重复拒掉。
    crate::deep::skill_guard::check(roots, dir_name, description.trim(), body)?;
    write_rendered_draft(roots, origin, dir_name, raw, provenance)
}

fn write_rendered_draft(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
    raw: String,
    provenance: &DraftProvenance,
) -> Result<DraftDetail, String> {
    // 草稿最终会变成 `.agents` 里的技能；没托管之前，连往那里写草稿都不行。
    // 新草稿现在默认落 `.kivai`，所以这条只会拦住旧的外部草稿路径和以后别的调用方。
    if origin.is_external() {
        require_managed(roots, origin, dir_name)?;
    }
    let dir = draft_dir(roots, origin, dir_name)
        .ok_or_else(|| "没有项目目录，不能写项目技能草稿。".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|error| format!("建草稿目录失败：{error}"))?;

    let old_meta = read_meta(&dir);
    let created_at = if old_meta.created_at.is_empty() {
        chrono::Local::now().to_rfc3339()
    } else {
        old_meta.created_at
    };

    write_atomic(&dir.join(SKILL_FILE), raw.as_bytes())
        .map_err(|error| format!("写草稿失败：{error}"))?;
    let meta = DraftMeta {
        created_at,
        source: provenance.source.trim().to_string(),
        session_id: provenance.session_id.clone(),
        message_id: provenance.message_id.clone(),
        tools: provenance.tools.clone(),
        tool_calls: provenance.tool_calls,
    };
    let meta_text = serde_json::to_string_pretty(&meta)
        .map_err(|error| format!("写草稿元信息失败：{error}"))?;
    write_atomic(&dir.join(META_FILE), meta_text.as_bytes())
        .map_err(|error| format!("写草稿元信息失败：{error}"))?;
    bump_generation();
    read_draft(roots, origin, dir_name)
}

/// 用户手动保存草稿：改描述/正文，也可以改名、换作用域。
///
/// 模型写草稿要走 `skill_guard` 的写前防线；用户自己改是明确操作，只做格式和
/// 大小校验。草稿目录连同 `meta.json` 一起搬，创建时间/来源不丢。
pub fn save_draft_edited(
    source: &Roots,
    origin: Origin,
    dir_name: &str,
    new_name: &str,
    target: &Roots,
    target_origin: Origin,
    description: &str,
    body: &str,
) -> Result<DraftDetail, String> {
    let new_name = new_name.trim();
    if (origin.is_external() || target_origin.is_external())
        && (origin != target_origin || new_name != dir_name)
    {
        return Err("项目自带的草稿（.agents）不能改名或换作用域。".to_string());
    }
    // 外部草稿仍然只在托管之后才允许改（和写草稿的闸门保持一致）。
    if origin.is_external() {
        require_managed(source, origin, dir_name)?;
    }
    let source_root = origin
        .root(source)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    let target_root = target_origin
        .root(target)
        .ok_or_else(|| "没有目标项目目录。".to_string())?;
    let src_dir = checked_dir(&source_root.join(DRAFTS_DIR), dir_name)?;
    if !src_dir.join(SKILL_FILE).is_file() {
        return Err(format!("没有叫「{dir_name}」的待审核技能。"));
    }
    let old_raw = std::fs::read_to_string(src_dir.join(SKILL_FILE))
        .map_err(|error| format!("读草稿失败：{error}"))?;
    let (_, existing_description) = frontmatter(&old_raw, dir_name);
    // 名字/描述/正文的校验和渲染都在这里；和模型路径同一份规则，只是描述没改
    // 时不卡长度。
    let raw = preview_draft_edited(new_name, description, body, &existing_description)?;
    let dst_dir = target_root.join(DRAFTS_DIR).join(new_name);
    let same = same_path(&src_dir, &dst_dir);
    if dst_dir.exists() && !same {
        return Err(format!("目标位置已经有叫「{new_name}」的草稿。"));
    }
    if !same {
        move_dir(&src_dir, &dst_dir).map_err(|error| format!("移动草稿失败：{error}"))?;
    }
    write_atomic(&dst_dir.join(SKILL_FILE), raw.as_bytes())
        .map_err(|error| format!("写草稿失败：{error}"))?;
    bump_generation();
    read_draft(target, target_origin, new_name)
}

/// 采纳草稿。目标已存在时先把旧版归档，再把草稿目录移过去。
pub fn accept_draft(
    roots: &Roots,
    origin: Origin,
    dir_name: &str,
) -> Result<SkillDetail, String> {
    require_managed(roots, origin, dir_name)?;
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    let draft_dir = checked_dir(&root.join(DRAFTS_DIR), dir_name)?;
    if !draft_dir.join(SKILL_FILE).is_file() {
        return Err(format!("没有叫「{dir_name}」的待审核技能。"));
    }
    let target = checked_dir(&root, dir_name)?;
    // 「启用 / 停用」也是用户对这条技能的长期决定：覆盖正文不该把它悄悄打开。
    let was_enabled = crate::deep::skill_state::read(&root, dir_name).enabled;
    if target.exists() {
        archive_dir(&root, dir_name)?;
        // 被覆盖的那一版已经进归档：它的使用账本/固定/锁定不再属于新版本。
        crate::deep::skill_state::clear(&root, dir_name);
    }
    move_dir(&draft_dir, &target).map_err(|error| format!("采纳失败：{error}"))?;
    let _ = std::fs::remove_file(target.join(META_FILE));
    // 覆盖旧版会把 `.state` 清掉（旧版的固定/锁定不再属于新版本），但「托管」
    // 和「启用」是用户对这条技能的长期决定：刚点完「采纳」就退回只读或者
    // 悄悄把停用的技能打开都不对。
    if origin.is_external() {
        let _ = crate::deep::skill_state::set_managed(&root, dir_name, true);
    }
    if !was_enabled {
        let _ = crate::deep::skill_state::set_enabled(&root, dir_name, false);
    }
    bump_generation();

    let raw = std::fs::read_to_string(target.join(SKILL_FILE))
        .map_err(|error| format!("读技能失败：{error}"))?;
    let (name, description) = frontmatter(&raw, dir_name);
    let state = crate::deep::skill_state::read(&root, dir_name);
    let entry = SkillEntry {
        dir_name: dir_name.to_string(),
        name,
        description,
        dir: target,
        scope: origin.scope(),
        origin,
        ambiguous: false,
        shadowed: false,
        duplicate: false,
        enabled: state.enabled,
        pinned: state.pinned,
        locked: state.locked,
        managed: managed_by(origin, &state),
        fingerprint: hash_bytes(raw.as_bytes()),
    };
    read_detail(&entry)
}

/// 弃用草稿。草稿是模型产物，直接删掉，不进归档。
pub fn discard_draft(roots: &Roots, origin: Origin, dir_name: &str) -> Result<(), String> {
    let root = origin
        .root(roots)
        .ok_or_else(|| "没有项目目录。".to_string())?;
    let dir = checked_dir(&root.join(DRAFTS_DIR), dir_name)?;
    if !dir.is_dir() {
        return Err(format!("没有叫「{dir_name}」的待审核技能。"));
    }
    std::fs::remove_dir_all(&dir).map_err(|error| format!("删除草稿失败：{error}"))?;
    bump_generation();
    Ok(())
}

impl Origin {
    fn root(self, roots: &Roots) -> Option<PathBuf> {
        roots.origin_dir(self)
    }
}

/// 缓存签名：任何一条 `SKILL.md` 的路径 / 大小 / mtime 变了，或者本进程写过盘，
/// 签名就变。技能内容本身不用再读一遍就能判断要不要重扫。
///
/// `.state/<目录名>.json` 的大小 / mtime 也算进去：启用 / 停用会改变模型能
/// 看到的技能集合，缓存必须跟着失效。
pub fn signature(roots: &Roots) -> u64 {
    let mut hasher = DefaultHasher::new();
    generation().hash(&mut hasher);
    for (origin, dir) in roots.origin_roots() {
        (origin as u8).hash(&mut hasher);
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = read
            .flatten()
            .filter_map(|item| {
                item.file_type()
                    .ok()
                    .filter(|kind| kind.is_dir())
                    .map(|_| item.file_name().to_string_lossy().to_string())
            })
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        for name in names {
            name.hash(&mut hasher);
            if let Ok(meta) = std::fs::metadata(dir.join(&name).join(SKILL_FILE)) {
                meta.len().hash(&mut hasher);
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0);
                modified.hash(&mut hasher);
            }
            let state_file = dir
                .join(super::skill_state::STATE_DIR)
                .join(format!("{name}.json"));
            if let Ok(meta) = std::fs::metadata(state_file) {
                meta.len().hash(&mut hasher);
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0);
                modified.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// 校验目录名。允许中文，但必须是安全的一层目录名。
pub fn validate_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("技能名不能为空。".to_string());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("技能名最多 {MAX_NAME_CHARS} 个字符。"));
    }
    if name.starts_with('.') {
        return Err("技能名不能以点开头。".to_string());
    }
    if name.chars().any(|c| {
        c.is_control()
            || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return Err("技能名里不能有路径分隔符或这些字符：/ \\ : * ? \" < > |".to_string());
    }
    Ok(())
}

fn validate_description(description: &str) -> Result<(), String> {
    validate_description_text(description)?;
    let count = description.trim().chars().count();
    if count > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "描述最多 {MAX_DESCRIPTION_CHARS} 个字符，现在有 {count} 个。"
        ));
    }
    Ok(())
}

/// 改已有技能/草稿时用：长度只在描述真的变了时才卡。升级前或外部导入的技能
/// 可能本来就超过上限，用户不改描述、只改正文/名字/作用域时原样保留，
/// 不能因为一个没碰过的字段把保存拦住（2026-12-25 用户定）。
fn validate_description_edited(description: &str, existing: &str) -> Result<(), String> {
    validate_description_text(description)?;
    if description.trim() == existing.trim() {
        return Ok(());
    }
    validate_description(description)
}

fn validate_description_text(description: &str) -> Result<(), String> {
    // 描述是 frontmatter 里的一行，逐行解析。换行/控制字符会把这一行拆开，
    // 后面再读就只剩半句；模型从 JSON 里带 `\n` 进来时必须在这里挡住。
    if description.chars().any(|c| c.is_control()) {
        return Err("技能描述不能有换行或控制字符。".to_string());
    }
    Ok(())
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn clip(text: &str, max: usize) -> String {
    // 其它控制字符（外部技能里可能有）也别带进系统提示词，统一换成空格。
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    // 截断时留一个省略号：否则被切掉的描述看起来像完整的一句。
    let take = max.saturating_sub(1);
    let mut out: String = text.chars().take(take).collect();
    out.push('…');
    out
}

fn read_meta(dir: &Path) -> DraftMeta {
    let Ok(text) = std::fs::read_to_string(dir.join(META_FILE)) else {
        return DraftMeta {
            created_at: modified_stamp(dir),
            source: String::new(),
            ..Default::default()
        };
    };
    serde_json::from_str(&text).unwrap_or_else(|_| DraftMeta {
        created_at: modified_stamp(dir),
        source: String::new(),
        ..Default::default()
    })
}

fn modified_stamp(dir: &Path) -> String {
    std::fs::metadata(dir)
        .and_then(|meta| meta.modified())
        .ok()
        .map(|time| {
            let utc: chrono::DateTime<chrono::Utc> = time.into();
            utc.with_timezone(&chrono::Local).to_rfc3339()
        })
        .unwrap_or_default()
}

fn snapshot_history(root: &Path, dir_name: &str, old_raw: &str) {
    let dir = root.join(HISTORY_DIR).join(dir_name);
    if std::fs::create_dir_all(&dir).is_err() {
        eprintln!("[技能] 历史目录建不出来：{}", dir.display());
        return;
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
    let path = dir.join(format!("{stamp}.md"));
    if let Err(error) = std::fs::write(&path, old_raw) {
        eprintln!("[技能] 历史版本写不进去：{error}");
        return;
    }
    prune_history(&dir);
}

fn prune_history(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = read
        .flatten()
        .filter(|item| item.file_type().map(|kind| kind.is_file()).unwrap_or(false))
        .map(|item| item.path())
        .collect();
    if files.len() <= HISTORY_KEEP {
        return;
    }
    files.sort_by_key(|path| path.file_name().map(|name| name.to_owned()));
    let remove = files.len() - HISTORY_KEEP;
    for path in files.into_iter().take(remove) {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "没有父目录"))?;
    let tmp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) if path.exists() => {
            // Windows 的 rename 不能覆盖已存在的文件。删除旧文件之后、第二次
            // rename 成功之前有一小段窗口：先把旧内容留一份，万一下一步也失败，
            // 至少把原文件写回去，不能两边都没了。
            let old = std::fs::read(path).ok();
            let result =
                std::fs::remove_file(path).and_then(|_| std::fs::rename(&tmp, path));
            if result.is_err() {
                if let Some(old) = old {
                    let _ = std::fs::write(path, old);
                }
                let _ = std::fs::remove_file(&tmp);
            }
            result
        }
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error)
        }
    }
}

fn render_new(name: &str, description: &str, body: &str) -> String {
    let frontmatter = vec![
        format!("name: {}", yaml_quote(name)),
        format!("description: {}", yaml_quote(description)),
    ];
    render(&frontmatter, body)
}

fn rewrite(
    old_raw: &str,
    dir_name: &str,
    new_name: Option<&str>,
    description: &str,
    body: &str,
) -> String {
    let (mut frontmatter, _) = split_frontmatter(old_raw);
    let existing_name = frontmatter
        .iter()
        .find_map(|line| line.strip_prefix("name:"))
        .map(unquote)
        .filter(|value| !value.is_empty());
    let name = new_name
        .map(str::to_string)
        .or(existing_name)
        .unwrap_or_else(|| dir_name.to_string());
    set_key(&mut frontmatter, "name", &name);
    set_key(&mut frontmatter, "description", description);
    render(&frontmatter, body)
}

fn set_key(frontmatter: &mut Vec<String>, key: &str, value: &str) {
    let prefix = format!("{key}:");
    if let Some(line) = frontmatter
        .iter_mut()
        .find(|line| line.starts_with(&prefix))
    {
        *line = format!("{key}: {}", yaml_quote(value));
    } else {
        frontmatter.push(format!("{key}: {}", yaml_quote(value)));
    }
}

fn render(frontmatter: &[String], body: &str) -> String {
    let body = body.trim_end();
    if body.is_empty() {
        format!("---\n{}\n---\n", frontmatter.join("\n"))
    } else {
        format!("---\n{}\n---\n\n{}\n", frontmatter.join("\n"), body)
    }
}

fn yaml_quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

/// 拆出 frontmatter 和正文。没有合法 frontmatter 时返回空 frontmatter + 全文正文。
fn split_frontmatter(text: &str) -> (Vec<String>, String) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.lines().next().map(|line| line.trim()) != Some("---") {
        return (Vec::new(), text.to_string());
    }
    let mut frontmatter = Vec::new();
    let mut body = Vec::new();
    let mut in_frontmatter = true;
    let mut first = true;
    for line in text.lines() {
        if first {
            first = false;
            continue;
        }
        if in_frontmatter {
            if line.trim() == "---" {
                in_frontmatter = false;
            } else {
                frontmatter.push(line.to_string());
            }
        } else {
            body.push(line);
        }
    }
    if in_frontmatter {
        // `---` 没闭合，整份当正文，别把半个头当元数据。
        return (Vec::new(), text.to_string());
    }
    (frontmatter, body.join("\n"))
}

/// 跳过 frontmatter 之后的正文。草稿相似度比较只看正文，不把元数据算进去。
pub(crate) fn body_only(text: &str) -> String {
    split_frontmatter(text).1
}

/// 从 `SKILL.md` 里抠出 `name` / `description`。只认顶格的键。
pub(crate) fn frontmatter(text: &str, dir_name: &str) -> (String, String) {
    let (lines, body) = split_frontmatter(text);
    let name =
        frontmatter_field(&lines, "name").unwrap_or_else(|| dir_name.to_string());
    let description = frontmatter_field(&lines, "description")
        .or_else(|| {
            body.lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .map(|line| line.chars().take(120).collect())
        })
        .unwrap_or_default();
    (name, description)
}

/// 取 frontmatter 里一个顶层字段的值。
///
/// 除了 `key: 值` 这种写法，还要认 YAML 的块标量和缩进续行——其它工具写的
/// `SKILL.md` 常见 `description: >` 下面再折几行；只取单行的话，描述会变成
/// 字面量 `>`。描述最终只是一行文字，所有续行按空格拼起来。
fn frontmatter_field(lines: &[String], key: &str) -> Option<String> {
    for (index, line) in lines.iter().enumerate() {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        // `namespace:` 之类不算这个字段。
        let Some(rest) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let first = rest.trim();
        // 引号包住的值按单行处理：跨行引号很少见，交给 `unquote` 就够了。
        if first.starts_with('"') || first.starts_with('\'') {
            let value = unquote(first);
            return (!value.is_empty()).then_some(value);
        }
        let mut parts: Vec<&str> = Vec::new();
        let block = first.is_empty() || first.starts_with('>') || first.starts_with('|');
        if !block {
            parts.push(first);
        }
        for next in &lines[index + 1..] {
            if next.trim().is_empty() {
                continue;
            }
            // 只有缩进行才属于这个值；遇到下一个顶层字段就停。
            if !next.starts_with(' ') && !next.starts_with('\t') {
                break;
            }
            parts.push(next.trim());
        }
        let joined = parts.join(" ");
        let joined = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn unquote(raw: &str) -> String {
    let value = raw.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value);
    value.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-skills-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, body: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn roots(dir: &TempDir) -> Roots {
        Roots::new(
            Some(dir.0.join("project")),
            dir.0.join("app-data").join("skills"),
        )
    }

    fn sample(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: \"{description}\"\n---\n\n{body}\n")
    }

    #[test]
    fn scans_three_roots_and_project_shadows_global() {
        let dir = TempDir::new("shadow");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "项目版", "项目正文"),
        );
        dir.write(
            "app-data/skills/deploy/SKILL.md",
            &sample("deploy", "全局版", "全局正文"),
        );
        dir.write(
            "app-data/skills/style/SKILL.md",
            &sample("style", "全局风格", "正文"),
        );
        let entries = scan(&roots(&dir));
        let deploy = entries.iter().find(|e| e.dir_name == "deploy" && e.scope == Scope::Project).unwrap();
        let global_deploy = entries.iter().find(|e| e.dir_name == "deploy" && e.scope == Scope::Global).unwrap();
        assert!(!deploy.shadowed);
        assert!(global_deploy.shadowed);
        assert_eq!(resolve_in(&entries, "deploy").unwrap().description, "项目版");
        let index = index_entries(
            &entries,
            crate::deep::skill_index::DEFAULT_MAX_ENTRIES,
            false,
        );
        assert_eq!(index.len(), 2);
        assert_eq!(index[0].name, "deploy");
        assert_eq!(index[1].name, "style");
    }

    /// 项目开关：项目自带的 `.agents` 不进索引，`.kivai` 和全局照旧。
    #[test]
    fn index_can_skip_project_agents_skills() {
        let dir = TempDir::new("skip-agents-index");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "项目自带", "正文"),
        );
        dir.write(
            "project/.kivai/skills/local/SKILL.md",
            &sample("local", "Kivai 沉淀", "正文"),
        );
        dir.write(
            "app-data/skills/style/SKILL.md",
            &sample("style", "全局", "正文"),
        );
        let entries = scan(&roots(&dir));
        let all = index_entries(
            &entries,
            crate::deep::skill_index::DEFAULT_MAX_ENTRIES,
            false,
        );
        assert!(
            all.iter()
                .any(|e| e.name == "deploy" && e.scope == Scope::Project)
        );
        let skipped = index_entries(
            &entries,
            crate::deep::skill_index::DEFAULT_MAX_ENTRIES,
            true,
        );
        assert!(!skipped.iter().any(|e| e.name == "deploy"));
        assert!(skipped.iter().any(|e| e.name == "local"));
        assert!(skipped.iter().any(|e| e.name == "style"));
    }

    /// 管理侧栏跨项目列技能：两个项目里的同名技能互不相干，不能判成冲突；
    /// 全局那条仍然只要有任一项目同名就被盖住。
    #[test]
    fn cross_project_same_names_do_not_conflict_and_global_stays_shadowed() {
        let dir = TempDir::new("multi-project");
        dir.write(
            "a/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "A 项目", "A 正文"),
        );
        dir.write(
            "b/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "B 项目", "B 正文"),
        );
        dir.write(
            "app-data/skills/deploy/SKILL.md",
            &sample("deploy", "全局", "全局正文"),
        );

        let a = scan_project(&dir.0.join("a"));
        let b = scan_project(&dir.0.join("b"));
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert!(!a[0].ambiguous && !a[0].duplicate && !a[0].shadowed);
        assert!(!b[0].ambiguous && !b[0].duplicate && !b[0].shadowed);

        let mut names = HashSet::new();
        names.insert("deploy".to_string());
        let global = scan_global(&dir.0.join("app-data").join("skills"), &names);
        assert_eq!(global.len(), 1);
        assert!(global[0].shadowed);
    }

    #[test]
    fn same_tier_different_content_is_ambiguous() {
        let dir = TempDir::new("ambiguous");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "旧的", "A"),
        );
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "新的", "B"),
        );
        let entries = scan(&roots(&dir));
        assert!(entries.iter().all(|e| e.ambiguous));
        assert!(resolve_in(&entries, "deploy").is_err());
    }

    /// 名字大小写不同也算同名：提示词索引按小写去重，这里不能又当成两条。
    #[test]
    fn case_insensitive_names_shadow_and_dedupe() {
        let dir = TempDir::new("case-shadow");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "项目版", "项目正文"),
        );
        dir.write(
            "app-data/skills/Deploy/SKILL.md",
            &sample("Deploy", "全局版", "全局正文"),
        );
        let entries = scan(&roots(&dir));
        let project = entries.iter().find(|e| e.scope == Scope::Project).unwrap();
        let global = entries.iter().find(|e| e.scope == Scope::Global).unwrap();
        assert!(!project.shadowed);
        assert!(global.shadowed);

        // 同一层里目录名只差大小写、内容一样：只保留一份。
        let dir = TempDir::new("case-copy");
        let text = sample("deploy", "同一份", "A");
        dir.write("project/.agents/skills/deploy/SKILL.md", &text);
        dir.write("project/.kivai/skills/Deploy/SKILL.md", &text);
        let entries = scan(&roots(&dir));
        assert_eq!(entries.iter().filter(|e| !e.duplicate).count(), 1);
    }

    #[test]
    fn identical_copies_are_deduped() {
        let dir = TempDir::new("copies");
        let text = sample("deploy", "同一份", "A");
        dir.write("project/.agents/skills/deploy/SKILL.md", &text);
        dir.write("project/.kivai/skills/deploy/SKILL.md", &text);
        let entries = scan(&roots(&dir));
        assert_eq!(entries.iter().filter(|e| !e.duplicate).count(), 1);
        assert!(resolve_in(&entries, "deploy").is_ok());
    }

    #[test]
    fn dot_directories_are_skipped() {
        let dir = TempDir::new("dots");
        dir.write(
            "project/.agents/skills/.archive/old/SKILL.md",
            &sample("old", "归档", "A"),
        );
        dir.write(
            "project/.agents/skills/.drafts/new/SKILL.md",
            &sample("new", "草稿", "A"),
        );
        dir.write(
            "project/.agents/skills/real/SKILL.md",
            &sample("real", "真的", "A"),
        );
        let entries = scan(&roots(&dir));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].dir_name, "real");
    }

    #[test]
    fn create_save_and_history() {
        let dir = TempDir::new("write");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        let created = create(&roots, Origin::Kivai, "deploy", "第一版", "正文一").unwrap();
        assert_eq!(created.name, "deploy");
        assert!(created.body.contains("正文一"));

        let saved = save(&roots, Origin::Kivai, "deploy", "第二版", "正文二").unwrap();
        assert_eq!(saved.description, "第二版");
        assert!(saved.body.contains("正文二"));
        let history = dir
            .0
            .join("project/.kivai/skills/.history/deploy");
        let count = std::fs::read_dir(history).unwrap().count();
        assert_eq!(count, 1);
    }

    #[test]
    fn history_lists_reads_and_restores_versions() {
        let dir = TempDir::new("history");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        create(&roots, Origin::Kivai, "deploy", "第一版", "正文一").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        save(&roots, Origin::Kivai, "deploy", "第二版", "正文二").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        save(&roots, Origin::Kivai, "deploy", "第三版", "正文三").unwrap();

        let list = history(&roots, Origin::Kivai, "deploy").unwrap();
        assert_eq!(list.len(), 2, "每次保存前留一份旧版");
        // 从新到旧。
        assert!(list[0].file > list[1].file);
        assert!(list[0].saved_at.starts_with("20"));
        assert!(list[0].size > 0);

        let oldest = read_history(&roots, Origin::Kivai, "deploy", &list[1].file).unwrap();
        assert!(oldest.contains("正文一"));
        assert!(oldest.contains("第一版"));

        let restored =
            restore_history(&roots, Origin::Kivai, "deploy", &list[1].file).unwrap();
        assert_eq!(restored.description, "第一版");
        assert!(restored.body.contains("正文一"));
        // 恢复前把「第三版」也留了一份，所以历史变成 3 份。
        assert_eq!(history(&roots, Origin::Kivai, "deploy").unwrap().len(), 3);

        assert!(read_history(&roots, Origin::Kivai, "deploy", "../x.md").is_err());
        assert!(read_history(&roots, Origin::Kivai, "..", &list[0].file).is_err());
    }

    #[test]
    fn create_rejects_bad_names_and_long_descriptions() {
        let dir = TempDir::new("validate");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        assert!(create(&roots, Origin::Agents, "../x", "d", "b").is_err());
        assert!(
            create(
                &roots,
                Origin::Agents,
                "ok",
                &"x".repeat(MAX_DESCRIPTION_CHARS + 1),
                "b"
            )
            .is_err()
        );
        assert!(create(&roots, Origin::Agents, "中文名", "可以", "正文").is_ok());
    }

    #[test]
    fn archive_moves_instead_of_deleting() {
        let dir = TempDir::new("archive");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        create(&roots, Origin::Kivai, "deploy", "描述", "正文").unwrap();
        archive(&roots, Origin::Kivai, "deploy").unwrap();
        assert!(!dir.0.join("project/.kivai/skills/deploy").exists());
        let archives: Vec<_> = std::fs::read_dir(dir.0.join("project/.kivai/skills/.archive"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(archives.len(), 1);
        assert!(scan(&roots).is_empty());
    }

    /// Windows 上目录里有文件被别的程序开着时，rename 整个目录会报拒绝访问；
    /// 归档要能退化成复制 + 删除，不能因此失败。
    #[test]
    fn archive_survives_an_open_file_handle() {
        let dir = TempDir::new("archive-open");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        create(&roots, Origin::Kivai, "deploy", "描述", "正文").unwrap();
        let skill_file = dir.0.join("project/.kivai/skills/deploy/SKILL.md");
        let held = std::fs::File::open(&skill_file).unwrap();
        archive(&roots, Origin::Kivai, "deploy").unwrap();
        drop(held);
        assert!(!dir.0.join("project/.kivai/skills/deploy").exists());
        let archived = std::fs::read_dir(dir.0.join("project/.kivai/skills/.archive"))
            .unwrap()
            .flatten()
            .next()
            .unwrap()
            .path();
        let text = std::fs::read_to_string(archived.join("SKILL.md")).unwrap();
        assert!(text.contains("正文"));
    }

    #[test]
    fn drafts_accept_and_discard() {
        let dir = TempDir::new("drafts");
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "旧版", "A"),
        );
        dir.write(
            "project/.kivai/skills/.drafts/deploy/SKILL.md",
            &sample("deploy", "草稿版", "B"),
        );
        dir.write(
            "project/.kivai/skills/.drafts/deploy/meta.json",
            "{\"created_at\":\"2026-11-16T10:00:00+08:00\",\"source\":\"model\"}",
        );
        let roots = roots(&dir);
        let list = drafts(&roots);
        assert_eq!(list.len(), 1);
        assert!(list[0].target_exists);
        assert_eq!(list[0].source, "model");

        accept_draft(&roots, Origin::Kivai, "deploy").unwrap();
        let detail = read_draft(&roots, Origin::Kivai, "deploy");
        assert!(detail.is_err());
        let entries = scan(&roots);
        assert_eq!(resolve_in(&entries, "deploy").unwrap().description, "草稿版");
        assert!(
            std::fs::read_dir(dir.0.join("project/.kivai/skills/.archive"))
                .unwrap()
                .count()
                > 0
        );
    }

    #[test]
    fn write_draft_shows_up_and_stays_out_of_skills() {
        let dir = TempDir::new("write-draft");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        let detail = write_draft(
            &roots,
            Origin::Kivai,
            "deploy",
            "一步步发布到测试服",
            "## 步骤\n\n1. 跑测试",
            "model",
        )
        .unwrap();
        assert_eq!(detail.name, "deploy");
        assert_eq!(detail.description, "一步步发布到测试服");
        assert_eq!(detail.body.trim(), "## 步骤\n\n1. 跑测试");
        assert!(!detail.created_at.is_empty());
        assert_eq!(detail.source, "model");
        assert!(!detail.target_exists);
        assert!(dir
            .0
            .join("project/.kivai/skills/.drafts/deploy/SKILL.md")
            .is_file());

        let list = drafts(&roots);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].source, "model");
        // 草稿不是技能：扫描和索引都看不到它。
        assert!(scan(&roots).is_empty());
    }

    #[test]
    fn background_provenance_lands_in_meta() {
        let dir = TempDir::new("draft-provenance");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        write_draft_with(
            &roots,
            Origin::Kivai,
            "merge-reports",
            "合并多份报告",
            "## 步骤",
            &DraftProvenance {
                source: "后台评审".into(),
                session_id: Some("s1".into()),
                message_id: Some("m1".into()),
                tools: vec!["kivai_fs_read".into(), "run_command".into()],
                tool_calls: 7,
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(
            dir.0
                .join("project/.kivai/skills/.drafts/merge-reports/meta.json"),
        )
        .unwrap();
        let meta: DraftMeta = serde_json::from_str(&text).unwrap();
        assert_eq!(meta.session_id.as_deref(), Some("s1"));
        assert_eq!(meta.message_id.as_deref(), Some("m1"));
        assert_eq!(meta.tools, vec!["kivai_fs_read", "run_command"]);
        assert_eq!(meta.tool_calls, 7);
        // 前台工具写的草稿没有溯源字段，老 meta.json 也照样能读。
        write_draft(&roots, Origin::Kivai, "plain", "普通草稿", "正文", "模型").unwrap();
        let text = std::fs::read_to_string(
            dir.0.join("project/.kivai/skills/.drafts/plain/meta.json"),
        )
        .unwrap();
        let meta: DraftMeta = serde_json::from_str(&text).unwrap();
        assert!(meta.session_id.is_none());
        assert_eq!(meta.source, "模型");
    }

    #[test]
    fn write_draft_overwrites_and_keeps_created_at() {
        let dir = TempDir::new("write-draft-again");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        let first = write_draft(&roots, Origin::Kivai, "deploy", "第一版", "A", "model").unwrap();
        let second =
            write_draft(&roots, Origin::Kivai, "deploy", "第二版", "B", "model").unwrap();
        assert_eq!(first.created_at, second.created_at);
        assert_eq!(second.description, "第二版");
        assert_eq!(second.body.trim(), "B");
        assert_eq!(drafts(&roots).len(), 1);
    }

    #[test]
    fn write_draft_rejects_bad_input() {
        let dir = TempDir::new("write-draft-bad");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        assert!(write_draft(&roots, Origin::Kivai, "", "描述", "正文", "model").is_err());
        assert!(write_draft(&roots, Origin::Kivai, "deploy", "描述", "  \n", "model").is_err());
        assert!(write_draft(
            &roots,
            Origin::Kivai,
            "deploy",
            "第一行\n第二行",
            "正文",
            "model"
        )
        .is_err());
        let long: String = "x".repeat(MAX_DESCRIPTION_CHARS + 1);
        assert!(write_draft(&roots, Origin::Kivai, "deploy", &long, "正文", "model").is_err());
        let huge = "x".repeat(MAX_DRAFT_BYTES + 1);
        assert!(write_draft(&roots, Origin::Kivai, "deploy", "描述", &huge, "model").is_err());
        assert!(drafts(&roots).is_empty());
    }

    #[test]
    fn management_commands_reject_names_that_escape_the_root() {
        let dir = TempDir::new("escape");
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "部署", "正文"),
        );
        let roots = roots(&dir);
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let absolute = outside.to_string_lossy().to_string();

        for name in [
            "..",
            "../outside",
            "..\\outside",
            ".hidden",
            "a/b",
            "C:outside",
            absolute.as_str(),
        ] {
            assert!(
                save(&roots, Origin::Kivai, name, "描述", "正文").is_err(),
                "save 接受了 {name}"
            );
            assert!(
                archive(&roots, Origin::Kivai, name).is_err(),
                "archive 接受了 {name}"
            );
            assert!(
                read_draft(&roots, Origin::Kivai, name).is_err(),
                "read_draft 接受了 {name}"
            );
            assert!(
                accept_draft(&roots, Origin::Kivai, name).is_err(),
                "accept_draft 接受了 {name}"
            );
            assert!(
                discard_draft(&roots, Origin::Kivai, name).is_err(),
                "discard_draft 接受了 {name}"
            );
        }
        assert!(outside.is_dir(), "根外的目录不能被删");
        assert!(dir.0.join("project/.kivai/skills/deploy/SKILL.md").is_file());
    }

    #[test]
    fn save_rejects_a_body_over_the_read_cap() {
        let dir = TempDir::new("save-huge");
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "部署", "正文"),
        );
        let roots = roots(&dir);
        let huge = "x".repeat(MAX_DRAFT_BYTES + 1);
        assert!(save(&roots, Origin::Kivai, "deploy", "部署", &huge).is_err());
        let raw = std::fs::read_to_string(
            dir.0.join("project/.kivai/skills/deploy/SKILL.md"),
        )
        .unwrap();
        assert_eq!(raw, sample("deploy", "部署", "正文"));
    }

    #[test]
    fn support_files_are_listed_without_reading() {
        let dir = TempDir::new("support");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "描述", "正文"),
        );
        dir.write(
            "project/.agents/skills/deploy/references/api.md",
            "# api",
        );
        dir.write("project/.agents/skills/deploy/assets/logo.png", "not-really-png");
        let files = support_files(&dir.0.join("project/.agents/skills/deploy"));
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.path == "references/api.md"));
        assert!(files.iter().any(|f| f.path == "assets/logo.png"));
    }

    #[test]
    fn project_provided_skills_are_read_only_until_opted_in() {
        let dir = TempDir::new("external");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "项目自带", "正文"),
        );
        let roots = roots(&dir);
        let entry = scan(&roots)
            .into_iter()
            .find(|entry| entry.origin == Origin::Agents)
            .unwrap();
        assert!(!entry.managed, "项目自带技能默认不归 Kivai 维护");

        // 没有逐条托管：保存、归档、写草稿、采纳都不许。
        assert!(save(&roots, Origin::Agents, "deploy", "改", "改").is_err());
        assert!(archive(&roots, Origin::Agents, "deploy").is_err());
        assert!(write_draft(&roots, Origin::Agents, "deploy", "描述", "正文", "model").is_err());
        assert!(accept_draft(&roots, Origin::Agents, "deploy").is_err());
        // 读和列仍然正常。
        assert_eq!(scan(&roots).len(), 1);

        // 用户逐条打开托管之后，才允许改。
        let root = roots.origin_dir(Origin::Agents).unwrap();
        crate::deep::skill_state::set_managed(&root, "deploy", true).unwrap();
        let entry = scan(&roots)
            .into_iter()
            .find(|entry| entry.origin == Origin::Agents)
            .unwrap();
        assert!(entry.managed);
        assert!(save(&roots, Origin::Agents, "deploy", "改", "改").is_ok());
        assert!(write_draft(&roots, Origin::Agents, "deploy", "描述", "正文", "model").is_ok());

        // 收回托管：又回到只读。
        crate::deep::skill_state::set_managed(&root, "deploy", false).unwrap();
        assert!(save(&roots, Origin::Agents, "deploy", "再改", "再改").is_err());
    }

    #[test]
    fn multiline_descriptions_are_folded() {
        let dir = TempDir::new("frontmatter");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: >\n  部署到生产环境\n  之前先跑测试\n---\n\n正文\n",
        );
        dir.write(
            "project/.agents/skills/release/SKILL.md",
            "---\nname: release\ndescription: |-\n  发布版本\n  并打标签\n---\n\n正文\n",
        );
        let entries = scan(&roots(&dir));
        let deploy = entries.iter().find(|e| e.dir_name == "deploy").unwrap();
        assert_eq!(deploy.description, "部署到生产环境 之前先跑测试");
        let release = entries.iter().find(|e| e.dir_name == "release").unwrap();
        assert_eq!(release.description, "发布版本 并打标签");
    }

    #[test]
    fn non_utf8_skill_files_are_still_listed() {
        let dir = TempDir::new("gbk");
        let path = dir
            .0
            .join("project/.agents/skills/gbk/SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = b"---\nname: gbk\ndescription: \xe4\xb8\xad\xe6\x96\x87\n---\n\n".to_vec();
        bytes.extend_from_slice(&[0xFF, 0xFE, 0xB0, 0xA1]);
        std::fs::write(&path, bytes).unwrap();

        let entries = scan(&roots(&dir));
        let entry = entries
            .iter()
            .find(|e| e.dir_name == "gbk")
            .expect("非 UTF-8 不该让整条技能消失");
        assert_eq!(entry.name, "gbk");
        assert_eq!(entry.description, "中文");
    }

    #[test]
    fn clipped_descriptions_end_with_an_ellipsis() {
        let dir = TempDir::new("clip");
        let long = "很长的描述".repeat(20);
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", &long, "正文"),
        );
        let entries = scan(&roots(&dir));
        let index = index_entries(&entries, 100, false);
        assert_eq!(index.len(), 1);
        assert!(index[0].description.ends_with('…'));
        assert!(index[0].description.chars().count() <= INDEX_DESCRIPTION_CHARS);
    }

    #[test]
    fn save_allows_an_unchanged_overlong_description() {
        let dir = TempDir::new("overlong-desc");
        let long = "长".repeat(MAX_DESCRIPTION_CHARS + 50);
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", &long, "旧正文"),
        );
        let roots = roots(&dir);
        // 没改描述：只改正文照常保存，原描述原样留着。
        let saved = save(&roots, Origin::Kivai, "deploy", &long, "新正文").unwrap();
        assert_eq!(saved.description, long);
        assert_eq!(saved.body.trim(), "新正文");
        // 改了描述还超上限：拒绝，文件不动。
        let other = "改".repeat(MAX_DESCRIPTION_CHARS + 1);
        assert!(save(&roots, Origin::Kivai, "deploy", &other, "又改").is_err());
        let raw = std::fs::read_to_string(
            dir.0.join("project/.kivai/skills/deploy/SKILL.md"),
        )
        .unwrap();
        assert!(raw.contains("新正文"));
        // 改成上限以内：通过。
        let short = "短".repeat(MAX_DESCRIPTION_CHARS);
        assert!(save(&roots, Origin::Kivai, "deploy", &short, "新正文").is_ok());
    }

    #[test]
    fn save_draft_edited_allows_an_unchanged_overlong_description() {
        let dir = TempDir::new("overlong-draft");
        let long = "长".repeat(MAX_DESCRIPTION_CHARS + 50);
        dir.write(
            "project/.kivai/skills/.drafts/deploy/SKILL.md",
            &sample("deploy", &long, "旧正文"),
        );
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        let edited = save_draft_edited(
            &roots,
            Origin::Kivai,
            "deploy",
            "deploy",
            &roots,
            Origin::Kivai,
            &long,
            "新正文",
        )
        .unwrap();
        assert_eq!(edited.description, long);
        assert_eq!(edited.body.trim(), "新正文");
        let other = "改".repeat(MAX_DESCRIPTION_CHARS + 1);
        assert!(save_draft_edited(
            &roots,
            Origin::Kivai,
            "deploy",
            "deploy",
            &roots,
            Origin::Kivai,
            &other,
            "又改",
        )
        .is_err());
    }

    #[test]
    fn accepting_an_external_draft_keeps_it_managed() {
        let dir = TempDir::new("accept-external");
        dir.write(
            "project/.agents/skills/deploy/SKILL.md",
            &sample("deploy", "旧描述", "旧正文"),
        );
        dir.write(
            "project/.agents/skills/.drafts/deploy/SKILL.md",
            &sample("deploy", "新描述", "新正文"),
        );
        let roots = roots(&dir);
        let root = roots.origin_dir(Origin::Agents).unwrap();
        crate::deep::skill_state::set_managed(&root, "deploy", true).unwrap();

        let detail = accept_draft(&roots, Origin::Agents, "deploy").unwrap();
        assert!(detail.managed, "采纳之后不该退回未托管");
        assert!(detail.body.contains("新正文"));
        let entry = scan(&roots)
            .into_iter()
            .find(|e| e.dir_name == "deploy")
            .unwrap();
        assert!(entry.managed);
    }

    #[test]
    fn accepting_a_draft_keeps_a_disabled_skill_disabled() {
        let dir = TempDir::new("accept-disabled");
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "旧描述", "旧正文"),
        );
        dir.write(
            "project/.kivai/skills/.drafts/deploy/SKILL.md",
            &sample("deploy", "新描述", "新正文"),
        );
        let roots = roots(&dir);
        let root = roots.origin_dir(Origin::Kivai).unwrap();
        crate::deep::skill_state::set_enabled(&root, "deploy", false).unwrap();

        let detail = accept_draft(&roots, Origin::Kivai, "deploy").unwrap();
        assert!(!detail.enabled, "采纳不该悄悄把停用的技能打开");
        assert!(detail.body.contains("新正文"));
        let entry = scan(&roots)
            .into_iter()
            .find(|e| e.dir_name == "deploy")
            .unwrap();
        assert!(!entry.enabled);
    }

    #[test]
    fn disabled_project_skill_leaves_the_index_and_stops_shadowing() {
        let dir = TempDir::new("disabled-index");
        dir.write(
            "project/.kivai/skills/deploy/SKILL.md",
            &sample("deploy", "项目版", "项目正文"),
        );
        dir.write(
            "app-data/skills/deploy/SKILL.md",
            &sample("deploy", "全局版", "全局正文"),
        );
        let roots = roots(&dir);
        let project_root = roots.origin_dir(Origin::Kivai).unwrap();
        crate::deep::skill_state::set_enabled(&project_root, "deploy", false).unwrap();

        let entries = scan(&roots);
        let project = entries.iter().find(|e| e.scope == Scope::Project).unwrap();
        assert!(!project.enabled);
        let global = entries.iter().find(|e| e.scope == Scope::Global).unwrap();
        assert!(!global.shadowed, "停用的项目技能不该再盖住全局");

        let index = index_entries(&entries, 100, false);
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].description, "全局版");
    }

    #[test]
    fn kivai_and_global_are_always_managed() {
        let fresh = crate::deep::skill_state::SkillState::default();
        assert!(managed_by(Origin::Kivai, &fresh));
        assert!(managed_by(Origin::Global, &fresh));
        assert!(!managed_by(Origin::Agents, &fresh));

        let mut opted_in = fresh.clone();
        opted_in.managed = true;
        assert!(managed_by(Origin::Agents, &opted_in));
    }

    #[test]
    fn signature_changes_after_write() {
        let dir = TempDir::new("signature");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        let before = signature(&roots);
        create(&roots, Origin::Agents, "deploy", "描述", "正文").unwrap();
        let after = signature(&roots);
        assert_ne!(before, after);
    }

    #[test]
    fn relocate_carries_history_and_state_both_ways() {
        let dir = TempDir::new("relocate");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        create(&roots, Origin::Kivai, "deploy", "发布", "第一版").unwrap();
        save(&roots, Origin::Kivai, "deploy", "发布", "第二版").unwrap();
        let project_root = roots.origin_dir(Origin::Kivai).unwrap();
        crate::deep::skill_state::set_flags(&project_root, "deploy", Some(true), Some(true))
            .unwrap();

        // 项目 → 全局：目录、历史、账本一起过去。
        relocate(&roots, Origin::Kivai, "deploy", &roots, Origin::Global, "deployed").unwrap();
        assert!(!dir.0.join("project/.kivai/skills/deploy").exists());
        assert!(dir.0.join("app-data/skills/deployed/SKILL.md").is_file());
        assert!(dir.0.join("app-data/skills/.history/deployed").is_dir());
        assert!(!dir.0.join("project/.kivai/skills/.state/deploy.json").exists());
        let state = crate::deep::skill_state::read(roots.global(), "deployed");
        assert!(state.pinned && state.locked);

        // 内容保存时把 frontmatter 的 name 一起改成新目录名。
        let detail = save_named(
            &roots,
            Origin::Global,
            "deployed",
            "新描述",
            "新正文",
            Some("deployed"),
        )
        .unwrap();
        assert_eq!(detail.name, "deployed");
        let raw = std::fs::read_to_string(dir.0.join("app-data/skills/deployed/SKILL.md")).unwrap();
        assert!(raw.contains("name: \"deployed\""), "{raw}");

        // 全局 → 另一个项目的 `.kivai`：账本跟回来。
        let project_b = dir.0.join("project-b");
        std::fs::create_dir_all(&project_b).unwrap();
        let target = Roots::new(Some(project_b.clone()), roots.global().to_path_buf());
        relocate(
            &roots,
            Origin::Global,
            "deployed",
            &target,
            Origin::Kivai,
            "deploy2",
        )
        .unwrap();
        assert!(project_b.join(".kivai/skills/deploy2/SKILL.md").is_file());
        assert!(project_b.join(".kivai/skills/.state/deploy2.json").is_file());
        assert!(!dir.0.join("app-data/skills/deployed").exists());
    }

    #[test]
    fn relocate_refuses_names_already_taken() {
        let dir = TempDir::new("relocate-taken");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        create(&roots, Origin::Kivai, "deploy", "项目版", "正文").unwrap();
        create(&roots, Origin::Global, "deploy", "全局版", "正文").unwrap();
        let err = relocate(&roots, Origin::Kivai, "deploy", &roots, Origin::Global, "deploy")
            .unwrap_err();
        assert!(err.contains("已经有"), "{err}");
        assert!(dir.0.join("project/.kivai/skills/deploy/SKILL.md").is_file());

        // 外部技能永远不参与改名/迁移。
        let err = relocate(&roots, Origin::Agents, "deploy", &roots, Origin::Global, "x")
            .unwrap_err();
        assert!(err.contains(".agents"), "{err}");
    }

    #[test]
    fn saving_a_draft_can_rename_and_move_it() {
        let dir = TempDir::new("draft-move");
        std::fs::create_dir_all(dir.0.join("project")).unwrap();
        let roots = roots(&dir);
        write_draft(&roots, Origin::Kivai, "deploy", "旧描述", "旧正文", "model").unwrap();
        let moved = save_draft_edited(
            &roots,
            Origin::Kivai,
            "deploy",
            "deployed",
            &roots,
            Origin::Global,
            "新描述",
            "新正文",
        )
        .unwrap();
        assert_eq!(moved.scope, Scope::Global);
        assert_eq!(moved.name, "deployed");
        assert_eq!(moved.description, "新描述");
        assert_eq!(moved.body.trim(), "新正文");
        // meta.json 跟着目录走：创建来源不丢。
        assert_eq!(moved.source, "model");
        assert!(dir.0.join("app-data/skills/.drafts/deployed/SKILL.md").is_file());
        assert!(!dir.0.join("project/.kivai/skills/.drafts/deploy").exists());

        // 目标已有同名草稿：拒绝，不覆盖。
        write_draft(&roots, Origin::Global, "taken", "占位", "正文", "model").unwrap();
        let err = save_draft_edited(
            &roots,
            Origin::Global,
            "deployed",
            "taken",
            &roots,
            Origin::Global,
            "新描述",
            "新正文",
        )
        .unwrap_err();
        assert!(err.contains("已经有"), "{err}");
    }
}
