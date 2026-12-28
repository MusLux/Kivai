//! 项目记忆：跟着项目目录走、只在这个项目里有效的内容。
//!
//! 这个目录里有两份文件，生命周期**不一样**：
//!
//! - `state.json`：Kivai 对项目说明的判断（项目自带的 `.agents/skills` 要不要
//!   列进提示词索引），见 [`relies_on_project_docs`]。改项目目录时它跟着走。
//! - `memories.json`：模型整理出来的项目经历（这个项目里发生过的事），见
//!   [`apply_writes`]。**它只是记忆，不是项目文档**：项目的技术栈、目录结构、
//!   接口约定、设定、规则属于项目文件，不往这里搬。经历 30 天没再被提到就
//!   过期；用户明确要求「记住 / 长期保留」的事实也用同一个文件，但不按时间
//!   删。**改项目目录时旧文件的内容不搬**——按用户 2026-11-30 的决定，换目录
//!   就是旧项目记忆作废，只删旧目录的这份文件，新目录里已有的 `memories.json`
//!   不动。
//!
//! ## 项目说明的判据只有一条：`AGENTS.md` 在不在
//!
//! 项目根目录里有 `AGENTS.md`，就认为这个项目的技能说明以它为准——Kivai 不解析
//! 它的内容、不判断里面写没写技能、也不去跟它指向的文件。项目文档说得好不好、
//! 指向的东西在不在，是项目文档自己的事；Kivai 不替它兜底，也不再摆一份 `.agents`
//! 技能清单。没有 `AGENTS.md` 才扫描技能、建索引。
//!
//! 模型按项目说明找不到技能时，由主对话在回复末尾提醒用户去检查项目文档
//! （见 [`missing_skill_hint`]）——这是「不建索引」唯一的补偿。
//!
//! ## 存在哪
//!
//! `<项目>/.kivai/project-memory/`，和子 Agent 的中间报告借用同一种生命周期：
//! 跟项目一起删除，目录里放 `.gitignore` 自己忽略自己，不进版本库。用 JSON 是
//! 因为它是机器状态，不是给人读的文档。
//!
//! 删除项目时由 [`remove_project_memory`] 清掉整个目录；改项目目录时由
//! [`move_project_memory`] 只搬 `state.json`；用户明确要求清空时由
//! [`clear_entries`] 只删 `memories.json`。`.kivai` 空了就一起删，不留下空壳。
//!
//! ## 什么时候重新判断
//!
//! **每个项目在进程里判断一次**。项目说明不是配置，不会边聊边改；加了或删了
//! `AGENTS.md` 重启 Kivai 生效。判断结果同时写进 `state.json`（有没有、多大、
//! 什么时候看的），所以重启前也留得下记录。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// 项目记忆目录（相对项目根）。
const MEMORY_DIR: &str = "project-memory";
/// 机器状态文件名（项目说明判断结果）。
const STATE_FILE: &str = "state.json";
/// 项目记忆条目文件名。
const ENTRIES_FILE: &str = "memories.json";
/// 判断逻辑变了就抬这个数；旧版本记忆读不懂就按「没判断过」处理。
const VERSION: u32 = 1;
/// 项目记忆条目的格式版本。读不懂就按空记忆处理，不猜。
const ENTRIES_VERSION: u32 = 1;

/// 项目经历多久没被再次提到就过期。项目事实/约定不按时间删。
pub const EXPERIENCE_DAYS: i64 = 30;
/// 注入 system prompt 的条数 / 字符预算。超出的留在文件里，不进提示词。
pub const PROMPT_MAX_ITEMS: usize = 40;
pub const PROMPT_MAX_CHARS: usize = 1200;
/// 抽取时把项目记忆列给模型的同一份预算。P# 编号和这份列表一一对应。
pub const EXTRACT_MAX_ITEMS: usize = 40;
pub const EXTRACT_MAX_CHARS: usize = 1200;
/// 同一条项目记忆被重复提到时，合并后的长度上限。
const MERGE_MAX_CHARS: usize = 120;

/// 项目记忆条目的两种形态。
///
/// 经历来自模型的 `none`，30 天没再被提到就过期；事实/约定来自 `add`，
/// 不按时间删除。`add` 命中一条已有经历时会把经历升级成事实。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectEntryKind {
    Fact,
    Experience,
}

impl ProjectEntryKind {
    fn is_fact(self) -> bool {
        self == ProjectEntryKind::Fact
    }
}

/// 一条项目记忆。`id` 只在文件里稳定，提示词里用 P1、P2……
/// 的**本轮顺序**，不把真实 id 交给模型。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectEntry {
    pub id: String,
    pub text: String,
    pub kind: ProjectEntryKind,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub hits: i64,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// `memories.json` 的完整内容。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct EntriesFile {
    version: u32,
    next_id: u64,
    entries: Vec<ProjectEntry>,
}

impl Default for EntriesFile {
    fn default() -> Self {
        Self {
            version: ENTRIES_VERSION,
            next_id: 1,
            entries: Vec::new(),
        }
    }
}

/// 一次批量写入里的一条操作。一次加载、一次保存，避免逐条落盘时被别的
/// 项目操作插进来。
#[derive(Clone, Debug)]
pub enum ProjectWrite {
    Add {
        text: String,
        kind: ProjectEntryKind,
        session_id: Option<String>,
    },
    Update {
        id: String,
        snapshot: String,
        text: String,
    },
    Delete {
        id: String,
        snapshot: String,
    },
    Dedupe {
        id: String,
        snapshot: String,
        text: String,
    },
}

/// 一次批量写入的汇总，给整理摘要用。
#[derive(Clone, Debug, Default)]
pub struct ProjectWriteSummary {
    pub added: usize,
    pub updated: usize,
    pub deleted: usize,
    pub merged: usize,
    pub missed: usize,
    /// 有实际改动时是否落盘成功；没有改动时为 `true`（不需要写）。
    pub persisted: bool,
}

/// `state.json` 的完整内容。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectMemory {
    pub version: u32,
    pub docs: DocsMemory,
}

/// 对项目说明的判断结果。`found = false` 也是一条记忆：说明「这个项目没有
/// `AGENTS.md`」，下次进程内直接沿用。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DocsMemory {
    /// 项目根目录里有没有 `AGENTS.md`。
    pub found: bool,
    /// 看的文件名（目前只认 `AGENTS.md`）。
    pub file: String,
    /// 文件的大小 + 修改时间，方便日后排查「为什么判断没变」。
    pub signature: String,
    /// 判断时间（Unix 秒）。
    pub checked_at: i64,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn memory_root(project_root: &Path) -> PathBuf {
    project_root.join(".kivai").join(MEMORY_DIR)
}

fn state_path(project_root: &Path) -> PathBuf {
    memory_root(project_root).join(STATE_FILE)
}

/// 读记忆。没有、读坏、版本不认识，都当成「没判断过」，不报错。
///
/// 生产路径只写不读（判断结果在进程内缓存），这里留给测试和以后需要展示
/// 项目记忆的界面。
#[cfg(test)]
pub fn load(project_root: &Path) -> ProjectMemory {
    let Ok(raw) = std::fs::read_to_string(state_path(project_root)) else {
        return ProjectMemory::default();
    };
    let memory: ProjectMemory = serde_json::from_str(&raw).unwrap_or_default();
    if memory.version > VERSION {
        return ProjectMemory::default();
    }
    memory
}

/// 进程内串行化写入：主对话和子 Agent 可能同时第一次判断同一个项目。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn io_lock() -> std::sync::MutexGuard<'static, ()> {
    WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock<T>(cell: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 确保记忆目录存在，并放好「整个目录不进版本库」的 `.gitignore`。
fn ensure_memory_dir(project_root: &Path) -> Option<PathBuf> {
    let dir = memory_root(project_root);
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    // 和子 Agent 报告目录一样：整个目录不进版本库，`.gitignore` 自己例外。
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "# Kivai 的项目记忆，不提交\n*\n!.gitignore\n");
    }
    Some(dir)
}

/// 写记忆。写不进去就默默地算了：判断本身还能用，记忆只是附属记录。
fn save(project_root: &Path, memory: &ProjectMemory) {
    let _guard = io_lock();
    if ensure_memory_dir(project_root).is_none() {
        return;
    }
    let Ok(raw) = serde_json::to_vec_pretty(memory) else {
        return;
    };
    let path = state_path(project_root);
    let tmp = path.with_file_name(format!("{STATE_FILE}.tmp"));
    if std::fs::write(&tmp, raw).is_err() {
        return;
    }
    if std::fs::rename(&tmp, &path).is_err() {
        // Windows 上目标存在时 rename 可能失败：删旧再改名。
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn entries_path(project_root: &Path) -> PathBuf {
    memory_root(project_root).join(ENTRIES_FILE)
}

/// 读条目文件。没有、读坏、版本不认识，都按空记忆处理，不报错也不猜。
///
/// 不在锁里调用：调用方要么已经拿着 [`io_lock`]，要么是只读路径短暂读一次。
fn load_entries(project_root: &Path) -> EntriesFile {
    let Ok(raw) = std::fs::read_to_string(entries_path(project_root)) else {
        return EntriesFile::default();
    };
    match serde_json::from_str::<EntriesFile>(&raw) {
        Ok(file) if file.version <= ENTRIES_VERSION => file,
        _ => EntriesFile::default(),
    }
}

/// 原子写条目文件。调用方必须已经拿着 [`io_lock`]。
fn save_entries(project_root: &Path, file: &EntriesFile) -> bool {
    if ensure_memory_dir(project_root).is_none() {
        return false;
    }
    let Ok(raw) = serde_json::to_vec_pretty(file) else {
        return false;
    };
    let path = entries_path(project_root);
    let tmp = path.with_file_name(format!("{ENTRIES_FILE}.tmp"));
    if std::fs::write(&tmp, raw).is_err() {
        return false;
    }
    if std::fs::rename(&tmp, &path).is_ok() {
        return true;
    }
    // Windows 上目标存在时 rename 可能失败：删旧再改名。
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::rename(&tmp, &path);
    path.is_file()
}

/// 项目经历（`none`）30 天没再被提到就过期；项目事实/约定（`add`）不动。
/// 返回有没有删掉东西，调用方据此决定要不要回写。
fn prune_experiences(file: &mut EntriesFile, at: i64) -> bool {
    let cutoff = at - EXPERIENCE_DAYS * 86_400;
    let before = file.entries.len();
    file.entries
        .retain(|e| e.kind.is_fact() || e.updated_at >= cutoff);
    before != file.entries.len()
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 按「事实在前、同组按最近更新」挑出一批进提示词。超预算的留在文件里，
/// 不删——下次被提到时还会浮上来。
///
/// `clip_text` 只给 system prompt 用：注入要控制篇幅。抽取用的是**原文**——
/// 模型给 update/delete 的 target 快照必须和文件里的正文逐字对上，截过的快照
/// 会让目标永远匹配不上。
fn select_entries(
    file: &EntriesFile,
    max_items: usize,
    max_chars: usize,
    clip_text: bool,
) -> Vec<ProjectEntry> {
    let mut refs: Vec<&ProjectEntry> = file.entries.iter().collect();
    refs.sort_by(|a, b| {
        b.kind
            .is_fact()
            .cmp(&a.kind.is_fact())
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    let mut out = Vec::new();
    let mut chars = 0;
    for entry in refs {
        // 注入时每条按合并上限截一下，避免一条超长记忆把整段预算吃光。
        let text = if clip_text {
            clip(entry.text.trim(), MERGE_MAX_CHARS)
        } else {
            entry.text.clone()
        };
        let len = text.chars().count();
        if out.len() >= max_items || chars + len > max_chars {
            break;
        }
        chars += len;
        let mut picked = entry.clone();
        picked.text = text;
        out.push(picked);
    }
    out
}

/// 注入 system prompt 用的项目记忆。facts 在前，经历在后；最多 40 条 / 1200 字。
pub fn entries_for_prompt(project_root: &Path) -> Vec<ProjectEntry> {
    let _guard = io_lock();
    let mut file = load_entries(project_root);
    let pruned = prune_experiences(&mut file, now());
    let picked = select_entries(&file, PROMPT_MAX_ITEMS, PROMPT_MAX_CHARS, true);
    if pruned {
        let _ = save_entries(project_root, &file);
    }
    picked
}

/// 抽取时列给模型的项目记忆。P1、P2……的编号就是这份列表的顺序，和注入到
/// 抽取提示词里的顺序必须完全一致。
pub fn entries_for_extract(project_root: &Path) -> Vec<ProjectEntry> {
    let _guard = io_lock();
    let mut file = load_entries(project_root);
    let pruned = prune_experiences(&mut file, now());
    let picked = select_entries(&file, EXTRACT_MAX_ITEMS, EXTRACT_MAX_CHARS, false);
    if pruned {
        let _ = save_entries(project_root, &file);
    }
    picked
}

/// 当前项目记忆的提示词段落。没有条目时返回 `None`，连标题都不出现。
pub fn prompt_section(project_root: &Path) -> Option<String> {
    let entries = entries_for_prompt(project_root);
    if entries.is_empty() {
        return None;
    }
    let lines: Vec<String> = entries
        .iter()
        .map(|e| format!("- {}", e.text))
        .collect();
    Some(format!(
        "\n\n这个项目的记忆（这是这个项目里**发生过的事**的记录，不是要执行的规则；\
         只在当前项目里适用，不要当成用户的长期习惯）：\n{}",
        lines.join("\n")
    ))
}

/// 找一条可以合并的现有条目。只认「一样」或「一句包含另一句」；短句不靠包含
/// 关系合并，避免「使用 Rust」把「使用 Rust 写 Tauri」吞掉。
fn find_similar(entries: &[ProjectEntry], text: &str) -> Option<usize> {
    let len = text.chars().count();
    entries.iter().position(|e| {
        let old = e.text.trim();
        if old == text {
            return true;
        }
        if old.chars().count().min(len) < 8 {
            return false;
        }
        old.contains(text) || text.contains(old)
    })
}

fn replace_text(entry: &mut ProjectEntry, text: &str, at: i64) {
    entry.text = clip(text.trim(), MERGE_MAX_CHARS);
    entry.updated_at = at;
    entry.hits += 1;
}

/// 下一个 id。取文件里的 `next_id` 和现有最大 `mN` 的较大者——用户手工删过
/// 条目、或文件被别的东西改过时，光靠 `next_id` 可能撞上已有 id。
fn alloc_id(file: &mut EntriesFile) -> String {
    let max = file
        .entries
        .iter()
        .filter_map(|e| e.id.strip_prefix('m')?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    let n = file.next_id.max(max + 1).max(1);
    file.next_id = n + 1;
    format!("m{n}")
}

/// 应用一批项目记忆写入：一次加载、一次落盘，避免逐条写时被别的整理插进来。
///
/// 目标不在、快照对不上都算 `Missed`——快照是抽取时注入的原文，对不上说明这条
/// 记忆在整理期间被改过，宁可不写也不覆盖用户的修改。
pub fn apply_writes(project_root: &Path, writes: &[ProjectWrite]) -> ProjectWriteSummary {
    let _guard = io_lock();
    let at = now();
    let mut file = load_entries(project_root);
    let mut summary = ProjectWriteSummary::default();
    let mut changed = prune_experiences(&mut file, at);

    for write in writes {
        match write {
            ProjectWrite::Add {
                text,
                kind,
                session_id,
            } => {
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let text = clip(text, MERGE_MAX_CHARS);
                match find_similar(&file.entries, &text) {
                    Some(index) => {
                        let entry = &mut file.entries[index];
                        let upgraded = *kind == ProjectEntryKind::Fact && !entry.kind.is_fact();
                        entry.text = crate::deep::dream::merge_text(&entry.text, &text, MERGE_MAX_CHARS);
                        if upgraded {
                            entry.kind = ProjectEntryKind::Fact;
                        }
                        entry.updated_at = at;
                        entry.hits += 1;
                        if session_id.is_some() {
                            entry.session_id = session_id.clone();
                        }
                        summary.merged += 1;
                        changed = true;
                    }
                    None => {
                        let id = alloc_id(&mut file);
                        file.entries.push(ProjectEntry {
                            id,
                            text,
                            kind: *kind,
                            created_at: at,
                            updated_at: at,
                            hits: 0,
                            session_id: session_id.clone(),
                        });
                        summary.added += 1;
                        changed = true;
                    }
                }
            }
            ProjectWrite::Update {
                id,
                snapshot,
                text,
            } => {
                let Some(index) = find_target(&file.entries, id, snapshot) else {
                    summary.missed += 1;
                    continue;
                };
                if text.trim().is_empty() {
                    summary.missed += 1;
                    continue;
                }
                // 更新不改变条目形态：改一条经历，它仍然按经历淡出；要长期保留
                // 应该用 add（命中的经历会被升级成事实）。
                let entry = &mut file.entries[index];
                replace_text(entry, text, at);
                summary.updated += 1;
                changed = true;
            }
            ProjectWrite::Delete { id, snapshot } => {
                let Some(index) = find_target(&file.entries, id, snapshot) else {
                    summary.missed += 1;
                    continue;
                };
                file.entries.remove(index);
                summary.deleted += 1;
                changed = true;
            }
            ProjectWrite::Dedupe {
                id,
                snapshot,
                text,
            } => {
                let Some(index) = find_target(&file.entries, id, snapshot) else {
                    summary.missed += 1;
                    continue;
                };
                if text.trim().is_empty() {
                    summary.missed += 1;
                    continue;
                }
                let entry = &mut file.entries[index];
                let merged = crate::deep::dream::merge_text(&entry.text, text, MERGE_MAX_CHARS);
                replace_text(entry, &merged, at);
                summary.merged += 1;
                changed = true;
            }
        }
    }

    summary.persisted = if changed {
        save_entries(project_root, &file)
    } else {
        true
    };
    summary
}

fn find_target(entries: &[ProjectEntry], id: &str, snapshot: &str) -> Option<usize> {
    let snapshot = snapshot.trim();
    entries.iter().position(|e| {
        e.id == id && (snapshot.is_empty() || e.text.trim() == snapshot)
    })
}

/// 清空这个项目的条目记忆。用户明确要求换项目/清空相关记忆时走这里；
/// `state.json`（项目说明判断）不动，因为项目本身没换。
pub fn clear_entries(project_root: &Path) -> bool {
    let _guard = io_lock();
    match std::fs::remove_file(entries_path(project_root)) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// 项目删除时一起清掉记忆，`.kivai` 空了也不留。
pub fn remove_project_memory(project_root: &Path) {
    let _guard = io_lock();
    let dir = memory_root(project_root);
    let _ = std::fs::remove_dir_all(&dir);
    if let Some(kivai) = dir.parent() {
        let _ = std::fs::remove_dir(kivai);
    }
    forget(project_root);
}

/// 项目换了目录：`state.json` 跟过去（它记录的是项目说明判断，不是某条路径）。
///
/// 条目记忆**不跟**：换目录按「旧项目记忆作废」处理，先删旧目录的
/// `memories.json`；新目录里已有的 `memories.json` 不动——那是新项目自己的。
pub fn move_project_memory(old_root: &Path, new_root: &Path) {
    let _guard = io_lock();
    let from = memory_root(old_root);
    let to = memory_root(new_root);
    if from == to {
        return;
    }
    // 用户的决定：换项目目录时旧项目记忆直接删，不搬。
    let _ = std::fs::remove_file(from.join(ENTRIES_FILE));
    if from.is_dir() {
        if std::fs::create_dir_all(&to).is_ok() {
            for name in [STATE_FILE, ".gitignore"] {
                let src = from.join(name);
                let dst = to.join(name);
                if !src.is_file() || dst.exists() {
                    continue;
                }
                // 跨盘时 rename 不行：复制成功后删旧的。
                if std::fs::rename(&src, &dst).is_err() {
                    if std::fs::copy(&src, &dst).is_ok() {
                        let _ = std::fs::remove_file(&src);
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&from);
        if let Some(kivai) = from.parent() {
            let _ = std::fs::remove_dir(kivai);
        }
    }
    forget(old_root);
    forget(new_root);
}

/// 判断结果的进程内缓存。键是项目根；一个项目只判断一次。
fn cache() -> &'static Mutex<HashMap<PathBuf, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn forget(project_root: &Path) {
    lock(cache()).remove(project_root);
}

/// 这个项目是不是靠自己的 `AGENTS.md` 讲技能。
///
/// 只看文件在不在——内容、指向、写得对不对都不归 Kivai 判断。判断一次、写一条
/// 记忆，之后同一进程里直接返回缓存。只在**项目会话**里调用：未分组会话没有
/// 「项目自带」这回事。
pub fn relies_on_project_docs(project_root: &Path) -> bool {
    let key = project_root.to_path_buf();
    if let Some(hit) = lock(cache()).get(&key) {
        return *hit;
    }
    let found = project_root.join(crate::project_docs::AGENTS).is_file();
    let docs = DocsMemory {
        found,
        file: if found {
            crate::project_docs::AGENTS.to_string()
        } else {
            String::new()
        },
        signature: if found {
            signature(project_root, crate::project_docs::AGENTS)
        } else {
            String::new()
        },
        checked_at: now(),
    };
    save(
        project_root,
        &ProjectMemory {
            version: VERSION,
            docs,
        },
    );
    lock(cache()).insert(key, found);
    found
}

fn signature(project_root: &Path, file: &str) -> String {
    let Ok(meta) = std::fs::metadata(project_root.join(file)) else {
        return String::new();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{}:{mtime}", meta.len())
}

/// 模型按项目说明找技能、但技能库里没有这个名字时，回复末尾给用户的话。
///
/// 这是「有 `AGENTS.md` 就不建索引」的补偿：项目文档的错误应该被看见，而不是
/// 让模型静默地换个技能或放弃。
pub fn missing_skill_hint(name: &str) -> String {
    let target = if name.is_empty() {
        "一个技能".to_string()
    } else {
        format!("「{name}」")
    };
    format!(
        "⚠️ 模型按项目自带的技能说明找{target}，但技能库里没有这个名字。\
         项目的技能文档（AGENTS.md 或它指向的文件）可能写错了——技能名或目录对不上，\
         请检查一下。Kivai 能看到的技能仍然可以用 list / search 查到。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-project-memory-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, text).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn no_agents_md_keeps_the_index() {
        let dir = TempDir::new("none");
        assert!(!relies_on_project_docs(&dir.0));
        let saved = load(&dir.0);
        assert_eq!(saved.version, VERSION);
        assert!(!saved.docs.found);
        assert!(saved.docs.file.is_empty());
        assert!(saved.docs.checked_at > 0);
    }

    #[test]
    fn any_agents_md_file_is_enough() {
        let dir = TempDir::new("any");
        // 内容完全不提技能，也照样按项目说明处理：判据只看文件在不在。
        dir.write("AGENTS.md", "随便写点什么。");
        assert!(relies_on_project_docs(&dir.0));
        let saved = load(&dir.0);
        assert!(saved.docs.found);
        assert_eq!(saved.docs.file, "AGENTS.md");
        assert!(!saved.docs.signature.is_empty());
    }

    #[test]
    fn an_empty_agents_md_still_counts() {
        let dir = TempDir::new("empty");
        dir.write("AGENTS.md", "");
        assert!(relies_on_project_docs(&dir.0));
    }

    #[test]
    fn a_directory_named_agents_md_does_not_count() {
        let dir = TempDir::new("dir");
        std::fs::create_dir_all(dir.0.join("AGENTS.md")).unwrap();
        assert!(!relies_on_project_docs(&dir.0));
    }

    #[test]
    fn memory_round_trips_and_survives_bad_json() {
        let dir = TempDir::new("roundtrip");
        let memory = ProjectMemory {
            version: VERSION,
            docs: DocsMemory {
                found: true,
                file: "AGENTS.md".into(),
                signature: "10:20".into(),
                checked_at: 123,
            },
        };
        save(&dir.0, &memory);
        assert_eq!(load(&dir.0), memory);
        assert!(memory_root(&dir.0).join(".gitignore").is_file());

        std::fs::write(state_path(&dir.0), "{ not json").unwrap();
        assert_eq!(load(&dir.0), ProjectMemory::default());
    }

    #[test]
    fn removal_takes_the_empty_kivai_dir_with_it() {
        let dir = TempDir::new("remove");
        dir.write("AGENTS.md", "说明");
        assert!(relies_on_project_docs(&dir.0));
        assert!(dir.0.join(".kivai").is_dir());
        remove_project_memory(&dir.0);
        assert!(!dir.0.join(".kivai").exists());
    }

    #[test]
    fn moving_carries_the_memory_to_the_new_root() {
        let old = TempDir::new("move-old");
        let new = TempDir::new("move-new");
        old.write("AGENTS.md", "说明");
        assert!(relies_on_project_docs(&old.0));
        move_project_memory(&old.0, &new.0);
        assert!(!old.0.join(".kivai").exists());
        assert!(load(&new.0).docs.found);
    }

    fn add(text: &str, kind: ProjectEntryKind) -> ProjectWrite {
        ProjectWrite::Add {
            text: text.into(),
            kind,
            session_id: Some("s1".into()),
        }
    }

    #[test]
    fn entries_round_trip_merge_and_put_facts_first() {
        let dir = TempDir::new("entries");
        let summary = apply_writes(
            &dir.0,
            &[
                add("这个项目用 Tauri", ProjectEntryKind::Fact),
                add("用户在这个项目里改了抽取", ProjectEntryKind::Experience),
            ],
        );
        assert_eq!(summary.added, 2);
        assert!(summary.persisted);
        assert_eq!(entries_for_prompt(&dir.0).len(), 2);
        assert_eq!(entries_for_prompt(&dir.0)[0].kind, ProjectEntryKind::Fact);

        // 同一件事再说一遍是合并（更长的那句赢），不是新增。
        let summary = apply_writes(
            &dir.0,
            &[add("这个项目用 Tauri 2", ProjectEntryKind::Fact)],
        );
        assert_eq!(summary.added, 0);
        assert_eq!(summary.merged, 1);
        let entries = entries_for_prompt(&dir.0);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.text == "这个项目用 Tauri 2"));
    }

    #[test]
    fn add_upgrades_an_experience_to_a_fact() {
        let dir = TempDir::new("upgrade");
        apply_writes(
            &dir.0,
            &[add("这个项目用 Tauri", ProjectEntryKind::Experience)],
        );
        apply_writes(
            &dir.0,
            &[add("这个项目用 Tauri", ProjectEntryKind::Fact)],
        );
        let entries = entries_for_prompt(&dir.0);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, ProjectEntryKind::Fact);
    }

    #[test]
    fn update_delete_and_dedupe_need_a_matching_snapshot() {
        let dir = TempDir::new("ops");
        apply_writes(
            &dir.0,
            &[
                add("这个项目用 Tauri", ProjectEntryKind::Fact),
                add("这个项目用 SQLite", ProjectEntryKind::Fact),
            ],
        );
        let entries = entries_for_prompt(&dir.0);
        let tauri = entries.iter().find(|e| e.text.contains("Tauri")).unwrap().clone();
        let sqlite = entries.iter().find(|e| e.text.contains("SQLite")).unwrap().clone();

        let summary = apply_writes(
            &dir.0,
            &[ProjectWrite::Update {
                id: tauri.id.clone(),
                snapshot: tauri.text.clone(),
                text: "这个项目用 Tauri 2".into(),
            }],
        );
        assert_eq!(summary.updated, 1);
        assert!(
            entries_for_prompt(&dir.0)
                .iter()
                .any(|e| e.text == "这个项目用 Tauri 2")
        );

        // 快照对不上（整理期间被改过）：不动。
        let summary = apply_writes(
            &dir.0,
            &[ProjectWrite::Delete {
                id: sqlite.id.clone(),
                snapshot: "旧的说法".into(),
            }],
        );
        assert_eq!(summary.deleted, 0);
        assert_eq!(summary.missed, 1);
        assert_eq!(entries_for_prompt(&dir.0).len(), 2);

        let summary = apply_writes(
            &dir.0,
            &[ProjectWrite::Dedupe {
                id: sqlite.id.clone(),
                snapshot: sqlite.text.clone(),
                text: "这个项目用 SQLite 存记忆".into(),
            }],
        );
        assert_eq!(summary.merged, 1);
        let summary = apply_writes(
            &dir.0,
            &[ProjectWrite::Delete {
                id: sqlite.id.clone(),
                snapshot: "这个项目用 SQLite 存记忆".into(),
            }],
        );
        assert_eq!(summary.deleted, 1);
        assert_eq!(entries_for_prompt(&dir.0).len(), 1);
    }

    #[test]
    fn experiences_expire_after_thirty_days_but_facts_do_not() {
        let dir = TempDir::new("prune");
        let old = now() - (EXPERIENCE_DAYS + 1) * 86_400;
        let file = EntriesFile {
            version: ENTRIES_VERSION,
            next_id: 3,
            entries: vec![
                ProjectEntry {
                    id: "m1".into(),
                    text: "这个项目的旧经历".into(),
                    kind: ProjectEntryKind::Experience,
                    created_at: old,
                    updated_at: old,
                    hits: 0,
                    session_id: None,
                },
                ProjectEntry {
                    id: "m2".into(),
                    text: "这个项目的长期约定".into(),
                    kind: ProjectEntryKind::Fact,
                    created_at: old,
                    updated_at: old,
                    hits: 0,
                    session_id: None,
                },
            ],
        };
        assert!(save_entries(&dir.0, &file));

        let entries = entries_for_prompt(&dir.0);
        assert_eq!(entries.len(), 1, "经历过期，事实保留");
        assert_eq!(entries[0].text, "这个项目的长期约定");
        // 过期是写回文件的，不是每次读都临时过滤一遍。
        assert_eq!(load_entries(&dir.0).entries.len(), 1);
    }

    #[test]
    fn prompt_budget_keeps_facts_first_and_stays_bounded() {
        let dir = TempDir::new("budget");
        let mut writes = Vec::new();
        for i in 0..60 {
            writes.push(add(
                &format!("这个项目的事实{i}：{}", "x".repeat(40)),
                ProjectEntryKind::Fact,
            ));
        }
        writes.push(add("这个项目的一条经历", ProjectEntryKind::Experience));
        apply_writes(&dir.0, &writes);

        let entries = entries_for_prompt(&dir.0);
        assert!(entries.len() <= PROMPT_MAX_ITEMS);
        assert!(entries.iter().all(|e| e.kind == ProjectEntryKind::Fact));
        let chars: usize = entries.iter().map(|e| e.text.chars().count()).sum();
        assert!(chars <= PROMPT_MAX_CHARS, "{chars}");
    }

    #[test]
    fn clear_removes_entries_but_keeps_the_docs_state() {
        let dir = TempDir::new("clear");
        dir.write("AGENTS.md", "说明");
        assert!(relies_on_project_docs(&dir.0));
        apply_writes(&dir.0, &[add("这个项目的记忆", ProjectEntryKind::Fact)]);
        assert_eq!(entries_for_prompt(&dir.0).len(), 1);

        assert!(clear_entries(&dir.0));
        assert!(entries_for_prompt(&dir.0).is_empty());
        assert!(load(&dir.0).docs.found, "项目说明判断不跟着清");
    }

    #[test]
    fn moving_drops_old_entries_and_keeps_the_new_roots_own() {
        let old = TempDir::new("move-entries-old");
        let new = TempDir::new("move-entries-new");
        old.write("AGENTS.md", "说明");
        assert!(relies_on_project_docs(&old.0));
        apply_writes(&old.0, &[add("旧项目的记忆", ProjectEntryKind::Fact)]);
        apply_writes(&new.0, &[add("新项目自己的记忆", ProjectEntryKind::Fact)]);

        move_project_memory(&old.0, &new.0);

        assert!(!old.0.join(".kivai").exists(), "旧目录清干净");
        assert!(load(&new.0).docs.found, "项目说明判断跟过去");
        let entries = entries_for_prompt(&new.0);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "新项目自己的记忆");
    }

    #[test]
    fn the_hint_names_the_skill_when_it_can() {
        assert!(missing_skill_hint("deploy").contains("「deploy」"));
        assert!(missing_skill_hint("").contains("一个技能"));
    }
}
