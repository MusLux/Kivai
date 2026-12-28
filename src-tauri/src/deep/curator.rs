//! 技能维护（Curator）：定期看一遍技能，把长期没用过的标成「过期」；用户明确
//! 打开自动归档之后，才把过期更久、而且**确实用过**的技能移进 `.archive/`。
//!
//! ## 为什么默认只标过期、不归档
//!
//! 技能是用户自己的资料：手工放进项目目录的、从别的电脑拷过来的、打算以后再用
//! 的，都可能「很久没读」。自动移走它们比留着一堆不再出现的名字更让人恼火。
//! 所以默认那一档只做**可见的标记**，动目录必须由用户另外打开「自动归档」。
//!
//! 另外三条保底：
//!
//! - 从来没被模型读过（`use_count == 0`）的技能**永远不归档**：没用过不等于没用；
//! - 固定（`pinned`）和锁定（`locked`）的技能不标过期、不归档；
//! - 用户停用（`enabled == false`）的技能整条跳过：它本来就不在模型视野里，
//!   维护不去标过期，更不替用户归档；
//! - 项目自带的 `.agents` 技能默认不归技能维护管（它们是用户自己的资产），
//!   要用户逐条允许「Kivai 维护」之后才看；`.kivai` 和全局始终归 Kivai 管。
//!
//! ## 判断全是确定性的
//!
//! [`decide`] 只吃「现在时间、设置、这条技能的状态」，不调模型。过期、归档都是
//! 可预测的时间阈值，跑多少次结果一样；模型只在草稿评审那边出现，不参与删改。
//!
//! ## 调度
//!
//! [`spawn_scheduler`] 每 10 分钟看一次「到点没有」（上次运行 + 间隔），到点才
//! 扫盘。设置关着就什么都不做。手动「立即检查」不受总开关影响——那是用户当场
//! 点的动作，但仍然尊重「自动归档」这一档。
//!
//! ## 归档 = 移动
//!
//! 走和界面「归档」同一个 [`skills::archive_dir`]：整个目录移进
//! `<技能根>/.archive/<目录名>-<时间>/`，一个字节都不删。面板里列出归档记录，
//! 恢复就是把目录挪回去（目标位置已经有同名技能时拒绝）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use serde::Serialize;
use tauri::Emitter;

use crate::deep::skills::{self, Origin, Roots};
use crate::deep::skill_state::{self, SkillState};
use crate::db;
use crate::error::{Result, fail};

/// 总开关。**默认关**：自动维护用户的资料，必须用户主动打开。
const ENABLED_KEY: &str = "skill_curator_enabled";
/// 两次自动检查之间隔多少小时。
const INTERVAL_KEY: &str = "skill_curator_interval_hours";
/// 多久没用算过期。
const STALE_KEY: &str = "skill_curator_stale_days";
/// 多久没用才允许自动归档（从最后一次使用算起，不能短于过期天数）。
const ARCHIVE_AFTER_KEY: &str = "skill_curator_archive_days";
/// 自动归档开关。**默认关**：只标过期。
const AUTO_ARCHIVE_KEY: &str = "skill_curator_auto_archive";
/// 上次运行时间（Unix 秒）。
const LAST_RUN_KEY: &str = "skill_curator_last_run";

pub const DEFAULT_INTERVAL_HOURS: u64 = 24;
pub const DEFAULT_STALE_DAYS: u64 = 14;
pub const DEFAULT_ARCHIVE_DAYS: u64 = 30;
pub const MIN_INTERVAL_HOURS: u64 = 1;
pub const MAX_INTERVAL_HOURS: u64 = 24 * 30;
pub const MIN_DAYS: u64 = 1;
pub const MAX_DAYS: u64 = 3650;
/// 调度器看表的间隔。
const TICK: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CuratorSettings {
    pub enabled: bool,
    pub interval_hours: u64,
    pub stale_days: u64,
    pub archive_days: u64,
    pub auto_archive: bool,
}

impl Default for CuratorSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_hours: DEFAULT_INTERVAL_HOURS,
            stale_days: DEFAULT_STALE_DAYS,
            archive_days: DEFAULT_ARCHIVE_DAYS,
            auto_archive: false,
        }
    }
}

impl CuratorSettings {
    pub fn interval_seconds(&self) -> i64 {
        (self.interval_hours as i64) * 3600
    }
}

fn flag(conn: &Connection, key: &str) -> bool {
    matches!(db::get_meta(conn, key), Ok(Some(v)) if v == "1")
}

fn number(conn: &Connection, key: &str, default: u64, min: u64, max: u64) -> u64 {
    db::get_meta(conn, key)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

pub fn settings(conn: &Connection) -> CuratorSettings {
    let stale_days = number(conn, STALE_KEY, DEFAULT_STALE_DAYS, MIN_DAYS, MAX_DAYS);
    // 老版本可能留下「归档比过期还早」的组合；读的时候把它抬到过期天数，
    // 免得一过期的技能下一秒就被归档。
    let archive_days =
        number(conn, ARCHIVE_AFTER_KEY, DEFAULT_ARCHIVE_DAYS, MIN_DAYS, MAX_DAYS).max(stale_days);
    CuratorSettings {
        enabled: flag(conn, ENABLED_KEY),
        interval_hours: number(conn, INTERVAL_KEY, DEFAULT_INTERVAL_HOURS, MIN_INTERVAL_HOURS, MAX_INTERVAL_HOURS),
        stale_days,
        archive_days,
        auto_archive: flag(conn, AUTO_ARCHIVE_KEY),
    }
}

/// 存设置。越界的数在这里再收一次，界面传来的值也跑不出去。
pub fn set_settings(conn: &Connection, next: CuratorSettings) -> Result<CuratorSettings> {
    let interval = next.interval_hours.clamp(MIN_INTERVAL_HOURS, MAX_INTERVAL_HOURS);
    let stale = next.stale_days.clamp(MIN_DAYS, MAX_DAYS);
    let archive = next.archive_days.clamp(MIN_DAYS, MAX_DAYS);
    if archive < stale {
        return fail("「多久没用就归档」不能短于「多久没用算过期」。");
    }
    db::set_meta(conn, ENABLED_KEY, if next.enabled { "1" } else { "0" })?;
    db::set_meta(conn, AUTO_ARCHIVE_KEY, if next.auto_archive { "1" } else { "0" })?;
    db::set_meta(conn, INTERVAL_KEY, &interval.to_string())?;
    db::set_meta(conn, STALE_KEY, &stale.to_string())?;
    db::set_meta(conn, ARCHIVE_AFTER_KEY, &archive.to_string())?;
    Ok(settings(conn))
}

pub fn last_run_at(conn: &Connection) -> Option<i64> {
    db::get_meta(conn, LAST_RUN_KEY)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<i64>().ok())
}

fn set_last_run(conn: &Connection, at: i64) {
    let _ = db::set_meta(conn, LAST_RUN_KEY, &at.to_string());
}

/// 面板上的状态。`roots` 是当前会话能看到的范围（全局 + 当前项目）。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CuratorStatus {
    /// Unix 秒；`null` = 还没跑过。
    pub last_run_at: Option<i64>,
    /// 下一次自动检查的时间；总开关关着时是 `null`。
    pub next_due_at: Option<i64>,
    /// 当前范围里被标成过期的技能数。
    pub stale: usize,
    /// 当前范围里归档记录数。
    pub archived: usize,
}

pub fn status(conn: &Connection, roots: &Roots) -> CuratorStatus {
    let settings = settings(conn);
    let last_run = last_run_at(conn);
    let next_due = settings.enabled.then(|| match last_run {
        Some(at) => at + settings.interval_seconds(),
        None => skill_state::now(),
    });
    let mut stale = 0;
    for entry in skills::scan(roots) {
        // 项目自带、又没交给 Kivai 维护的技能不在维护范围里，旧的过期标记也不计数。
        // 用户停用的技能也不在：维护不看它，过期数也不该把它算进来。
        if !entry.managed || !entry.enabled {
            continue;
        }
        let Some(root) = roots.origin_dir(entry.origin) else {
            continue;
        };
        if skill_state::read(&root, &entry.dir_name).stale {
            stale += 1;
        }
    }
    CuratorStatus {
        last_run_at: last_run,
        next_due_at: next_due,
        stale,
        archived: archived(roots).len(),
    }
}

/// 一条归档记录。目录本身就在 `<技能根>/.archive/` 里，这里只读它的外观。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedSkill {
    pub origin: Origin,
    /// 归档目录名（`<原目录名>-<时间>`），恢复时用它定位。
    pub archive_name: String,
    /// 恢复后会用的原目录名。
    pub dir_name: String,
    pub name: String,
    pub description: String,
    /// 归档时间（本地时间字符串，取目录 mtime）。
    pub archived_at: String,
    /// 归档目录的绝对路径，界面上只用于提示。
    pub path: String,
}

/// 从 `deploy-20261116-123456` / `deploy-20261116-123456-2` 里取回 `deploy`。
///
/// 从右往左认：可选的数字后缀（同一秒归档了两次）、6 位时间、8 位日期，剩下的
/// 就是原目录名。目录名本身可以带 `-`，所以**必须**从右边开始认。
fn original_dir_name(archive_name: &str) -> Option<String> {
    let parts: Vec<&str> = archive_name.split('-').collect();
    let mut end = parts.len();
    if end >= 4
        && parts[end - 1].len() <= 3
        && !parts[end - 1].is_empty()
        && parts[end - 1].chars().all(|c| c.is_ascii_digit())
    {
        end -= 1;
    }
    if end < 3 {
        return None;
    }
    let time = parts[end - 1];
    let date = parts[end - 2];
    let digits = |s: &str, len: usize| s.len() == len && s.chars().all(|c| c.is_ascii_digit());
    if !digits(date, 8) || !digits(time, 6) {
        return None;
    }
    let original = parts[..end - 2].join("-");
    (!original.is_empty()).then_some(original)
}

/// 列当前范围的归档记录，从新到旧（按目录 mtime）。
pub fn archived(roots: &Roots) -> Vec<ArchivedSkill> {
    let mut out = Vec::new();
    for (origin, root) in roots.origin_roots() {
        out.extend(archived_in(origin, &root));
    }
    sort_archived(&mut out);
    out
}

/// 某一个根目录下的归档记录。左栏「归档技能」按勾选的项目逐个读，最后合并排序。
pub fn archived_in(origin: Origin, root: &Path) -> Vec<ArchivedSkill> {
    let mut out = Vec::new();
    let archive = root.join(skills::ARCHIVE_DIR);
    let Ok(read) = std::fs::read_dir(&archive) else {
        return out;
    };
    for item in read.flatten() {
        if !item.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let archive_name = item.file_name().to_string_lossy().to_string();
        if archive_name.starts_with('.') {
            continue;
        }
        let dir = item.path();
        let Some(dir_name) = original_dir_name(&archive_name) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(dir.join(skills::SKILL_FILE)) else {
            continue;
        };
        let (name, description) = skills::frontmatter(&raw, &dir_name);
        out.push(ArchivedSkill {
            origin,
            archive_name,
            dir_name,
            name,
            description,
            archived_at: archived_at(&dir),
            path: dir.display().to_string(),
        });
    }
    out
}

/// 多个根目录合并之后统一按时间倒序；时间相同按名字。
pub fn sort_archived(list: &mut [ArchivedSkill]) {
    list.sort_by(|a, b| b.archived_at.cmp(&a.archived_at).then_with(|| a.name.cmp(&b.name)));
}

fn archived_at(dir: &Path) -> String {
    dir.metadata()
        .and_then(|m| m.modified())
        .map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// 把一条归档恢复回原来的根目录。目标位置已经有同名技能时拒绝，不覆盖。
pub fn restore(
    roots: &Roots,
    origin: Origin,
    archive_name: &str,
) -> std::result::Result<String, String> {
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| "没有项目目录，不能恢复项目技能。".to_string())?;
    let (source, dir_name) = checked_archive(&root, archive_name)?;
    // 项目自带的技能只有在「托管」状态下才能被 Kivai 归档；`.state` 归档时
    // 已经清掉，所以看归档里那份快照。没有快照说明这条归档不是 Kivai 在用户
    // 授权下产生的，不替用户把它搬回去。
    if origin.is_external() && !archived_was_managed(&source) {
        return Err(format!(
            "「{dir_name}」这条归档不是托管状态下产生的，Kivai 不能自动恢复它；需要的话手动把目录移回去。"
        ));
    }
    let target = root.join(&dir_name);
    if target.exists() {
        return Err(format!(
            "「{dir_name}」已经回来了（或者有同名技能）；先把现在的处理掉再恢复。"
        ));
    }
    skills::move_dir(&source, &target).map_err(|error| format!("恢复失败：{error}"))?;
    // 快照只是归档侧的凭据，别让它混进恢复后的技能目录。
    let _ = std::fs::remove_file(target.join(skills::ARCHIVE_STATE_FILE));
    // 重新起算：恢复回来是一条「刚看到的」技能，不继承归档前的使用账本。
    // 项目自带技能顺便把托管恢复上——它是用户当初的授权，不是旧版的一部分。
    if origin.is_external() {
        let _ = skill_state::set_managed(&root, &dir_name, true);
    } else {
        skill_state::seed(&root, &dir_name);
    }
    skills::bump_generation();
    Ok(dir_name)
}

/// 归档技能的只读预览。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedDetail {
    pub dir_name: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub archived_at: String,
}

/// 读一条归档的内容。归档目录里就是当初那份 `SKILL.md`，只读、不碰状态。
pub fn read_archived(
    roots: &Roots,
    origin: Origin,
    archive_name: &str,
) -> std::result::Result<ArchivedDetail, String> {
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| "没有项目目录，不能读项目技能的归档。".to_string())?;
    let (source, dir_name) = checked_archive(&root, archive_name)?;
    let raw = std::fs::read_to_string(source.join(skills::SKILL_FILE))
        .map_err(|error| format!("读归档技能失败：{error}"))?;
    let (name, description) = skills::frontmatter(&raw, &dir_name);
    Ok(ArchivedDetail {
        dir_name,
        name,
        description,
        body: skills::body_only(&raw),
        archived_at: archived_at(&source),
    })
}

/// 彻底删除一条归档。不可恢复，界面侧必须先确认。
///
/// 项目自带的 `.agents` 只允许删 Kivai 在托管状态下产生的归档，和恢复是同一条
/// 判据：归档里没有托管快照的，不是 Kivai 在用户授权下动过的资产，不替用户删。
pub fn delete_archived(
    roots: &Roots,
    origin: Origin,
    archive_name: &str,
) -> std::result::Result<(), String> {
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| "没有项目目录，不能删项目技能的归档。".to_string())?;
    let (source, _) = checked_archive(&root, archive_name)?;
    if origin.is_external() && !archived_was_managed(&source) {
        return Err(
            "这条归档不是托管状态下产生的，Kivai 不能删除它；需要的话手动删掉目录。"
                .to_string(),
        );
    }
    std::fs::remove_dir_all(&source).map_err(|error| format!("删除归档失败：{error}"))
}

/// 校验归档名并定位目录。恢复/预览/删除共用同一道检查，防路径穿越。
fn checked_archive(
    root: &Path,
    archive_name: &str,
) -> std::result::Result<(PathBuf, String), String> {
    let name = archive_name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        return Err("归档名不合法。".to_string());
    }
    let source = root.join(skills::ARCHIVE_DIR).join(name);
    if !source.is_dir() {
        return Err("这条归档不在了。".to_string());
    }
    let dir_name =
        original_dir_name(name).ok_or_else(|| "认不出这条归档原来的目录名。".to_string())?;
    Ok((source, dir_name))
}

/// 归档目录里那份状态快照说这条技能当初是否托管。
fn archived_was_managed(archive: &Path) -> bool {
    std::fs::read(archive.join(skills::ARCHIVE_STATE_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice::<SkillState>(&raw).ok())
        .is_some_and(|state| state.managed)
}

/// 一次判断的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// 什么都不用做。
    None,
    MarkStale,
    ClearStale,
    Archive,
}

/// **唯一的判断点**：所有「过期 / 归档」都由这里决定，不调模型、不看文件内容。
pub(crate) fn decide(now: i64, settings: &CuratorSettings, state: &SkillState) -> Action {
    // 用户停用的技能维护一概不碰：它本来就不在模型视野里，标过期或自动归档
    // 都是背地里动用户的东西。重新打开之后按正常规则重新判断。
    if !state.enabled {
        return Action::None;
    }
    if state.pinned || state.locked {
        return Action::None;
    }
    let age = (now - state.activity_at()).max(0);
    let stale_after = (settings.stale_days as i64) * 86_400;
    let archive_after = (settings.archive_days as i64) * 86_400;
    if age >= stale_after {
        if settings.auto_archive && state.use_count > 0 && age >= archive_after {
            Action::Archive
        } else if !state.stale {
            Action::MarkStale
        } else {
            Action::None
        }
    } else if state.stale {
        Action::ClearStale
    } else {
        Action::None
    }
}

/// 一次运行的结果。
#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CuratorReport {
    pub ran_at: i64,
    pub stale_marked: usize,
    pub archived: usize,
    /// 处理失败的条数。失败不会中止整轮检查，剩下的技能照常处理。
    pub failed: usize,
}

fn project_paths(conn: &Connection) -> Result<Vec<PathBuf>> {
    let mut stmt = conn.prepare("SELECT path FROM projects WHERE archived_at IS NULL")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(PathBuf::from(row?));
    }
    Ok(out)
}

/// 跑一遍。`global` 是全局技能根。
///
/// 维护范围：全局 + 每个项目里的 `.kivai/skills`，再加上用户逐条允许托管的
/// `.agents/skills` 技能。项目自带、没托管的技能一个都不碰——连过期标记都不写。
///
/// 手动「立即检查」和调度器都走它。不改总开关：关着也能手动跑，但自动归档那档
/// 仍然只看设置。
pub fn run(
    db: &Arc<Mutex<Connection>>,
    global: &Path,
) -> std::result::Result<CuratorReport, String> {
    let (settings, projects) = {
        let conn = db
            .lock()
            .map_err(|_| "数据库锁被破坏了。".to_string())?;
        let settings = settings(&conn);
        let projects = project_paths(&conn).map_err(|error| error.to_string())?;
        (settings, projects)
    };

    let now = skill_state::now();
    let mut roots: Vec<(Origin, PathBuf)> = vec![(Origin::Global, global.to_path_buf())];
    for project in projects {
        roots.push((Origin::Agents, project.join(".agents").join("skills")));
        roots.push((Origin::Kivai, project.join(".kivai").join("skills")));
    }

    let mut report = CuratorReport {
        ran_at: now,
        ..Default::default()
    };
    let mut changed = false;
    for (origin, root) in roots {
        let Ok(read) = std::fs::read_dir(&root) else {
            continue;
        };
        for item in read.flatten() {
            if !item.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let dir_name = item.file_name().to_string_lossy().to_string();
            if dir_name.starts_with('.') {
                continue;
            }
            let dir = item.path();
            if !dir.join(skills::SKILL_FILE).is_file() {
                continue;
            }
            // 项目自带的 `.agents` 技能：先读状态，没托管就整条跳过，连
            // `first_seen` 都不播种——不能让维护顺手往用户的资产里写 `.state`。
            if origin.is_external()
                && !skill_state::read(&root, &dir_name).managed
            {
                continue;
            }
            let state = skill_state::seed(&root, &dir_name);
            // 一条技能出错（权限、被占用……）不该让整轮检查中止：剩下的照常处理，
            // 出错的记进 `failed`，下一轮再来。
            match decide(now, &settings, &state) {
                Action::None => {}
                Action::MarkStale => match skill_state::set_stale(&root, &dir_name, true) {
                    Ok(()) => {
                        report.stale_marked += 1;
                        changed = true;
                    }
                    Err(error) => {
                        eprintln!("[技能维护] 标记过期失败（{dir_name}）：{error}");
                        report.failed += 1;
                    }
                },
                Action::ClearStale => match skill_state::set_stale(&root, &dir_name, false) {
                    Ok(()) => changed = true,
                    Err(error) => {
                        eprintln!("[技能维护] 清除过期失败（{dir_name}）：{error}");
                        report.failed += 1;
                    }
                },
                Action::Archive => match skills::archive_dir(&root, &dir_name) {
                    Ok(_) => {
                        skill_state::clear(&root, &dir_name);
                        report.archived += 1;
                        changed = true;
                    }
                    Err(error) => {
                        eprintln!("[技能维护] 归档失败（{dir_name}）：{error}");
                        report.failed += 1;
                    }
                },
            }
        }
    }
    if changed {
        skills::bump_generation();
    }
    if let Ok(conn) = db.lock() {
        set_last_run(&conn, now);
    }
    Ok(report)
}

/// 后台调度：启动时看一次，之后每 10 分钟看一次。总开关和间隔都在这里判。
pub fn spawn_scheduler(
    app: tauri::AppHandle,
    db: Arc<Mutex<Connection>>,
    global: PathBuf,
) {
    tauri::async_runtime::spawn(async move {
        loop {
            let due = db
                .lock()
                .map(|conn| {
                    let settings = settings(&conn);
                    settings.enabled
                        && last_run_at(&conn)
                            .map(|at| skill_state::now() >= at + settings.interval_seconds())
                            .unwrap_or(true)
                })
                .unwrap_or(false);
            if due {
                match run(&db, &global) {
                    Ok(report) if report.stale_marked + report.archived > 0 => {
                        let _ = app.emit("skills-changed", ());
                    }
                    Ok(_) => {}
                    Err(error) => eprintln!("[技能维护] {error}"),
                }
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-curator-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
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

        fn db(&self) -> Arc<Mutex<Connection>> {
            Arc::new(Mutex::new(db::open(&self.0.join("kivai.db")).unwrap()))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn skill(name: &str) -> String {
        format!("---\nname: {name}\ndescription: {name}\n---\n\n正文。\n")
    }

    #[test]
    fn archive_names_round_trip() {
        assert_eq!(original_dir_name("deploy-20261116-123456").as_deref(), Some("deploy"));
        assert_eq!(
            original_dir_name("merge-reports-20261116-123456").as_deref(),
            Some("merge-reports")
        );
        assert_eq!(
            original_dir_name("merge-reports-20261116-123456-2").as_deref(),
            Some("merge-reports")
        );
        assert!(original_dir_name("not-an-archive").is_none());
        assert!(original_dir_name("20261116-123456").is_none());
    }

    #[test]
    fn defaults_are_off_and_clamped() {
        let t = TempDir::new("defaults");
        let conn = t.db();
        let conn = conn.lock().unwrap();
        let s = settings(&conn);
        assert!(!s.enabled && !s.auto_archive);
        assert_eq!(s.interval_hours, 24);
        assert_eq!(s.stale_days, 14);
        assert_eq!(s.archive_days, 30);

        let saved = set_settings(
            &conn,
            CuratorSettings {
                enabled: true,
                interval_hours: 0,
                stale_days: 0,
                archive_days: 999_999,
                auto_archive: true,
            },
        )
        .unwrap();
        assert_eq!(saved.interval_hours, 1);
        assert_eq!(saved.stale_days, 1);
        assert_eq!(saved.archive_days, 3650);
        assert!(saved.enabled && saved.auto_archive);
    }

    #[test]
    fn archive_days_cannot_be_shorter_than_stale_days() {
        let t = TempDir::new("archive-shorter");
        let conn = t.db();
        let conn = conn.lock().unwrap();
        assert!(set_settings(
            &conn,
            CuratorSettings {
                stale_days: 30,
                archive_days: 7,
                ..Default::default()
            },
        )
        .is_err());
        // 被拒绝时不能留下半套设置。
        let now = settings(&conn);
        assert_eq!(now.stale_days, 14);
        assert_eq!(now.archive_days, 30);
    }

    #[test]
    fn old_archive_days_shorter_than_stale_are_lifted_on_read() {
        let t = TempDir::new("archive-old");
        let conn = t.db();
        let conn = conn.lock().unwrap();
        db::set_meta(&conn, STALE_KEY, "30").unwrap();
        db::set_meta(&conn, ARCHIVE_AFTER_KEY, "7").unwrap();
        let now = settings(&conn);
        assert_eq!(now.stale_days, 30);
        assert_eq!(now.archive_days, 30);
    }

    fn state(first_seen: i64, last_used: i64, use_count: u64) -> SkillState {
        SkillState {
            first_seen,
            last_used,
            use_count,
            ..Default::default()
        }
    }

    #[test]
    fn stale_is_a_mark_and_never_used_is_never_archived() {
        let now = 1_000_000_000;
        let mut s = CuratorSettings::default();
        s.auto_archive = true;
        // 从来没有用过：就算远超归档期限，也只标过期。
        let never = state(now - 400 * 86_400, 0, 0);
        assert_eq!(decide(now, &s, &never), Action::MarkStale);
        let mut never_stale = never.clone();
        never_stale.stale = true;
        assert_eq!(decide(now, &s, &never_stale), Action::None);
        // 用过、且过期够久：才归档。
        let used = state(now - 400 * 86_400, now - 60 * 86_400, 3);
        assert_eq!(decide(now, &s, &used), Action::Archive);
    }

    #[test]
    fn auto_archive_off_only_marks() {
        let now = 1_000_000_000;
        let s = CuratorSettings::default();
        let used = state(now - 400 * 86_400, now - 100 * 86_400, 5);
        assert_eq!(decide(now, &s, &used), Action::MarkStale);
    }

    #[test]
    fn pin_and_lock_are_exempt() {
        let now = 1_000_000_000;
        let mut s = CuratorSettings::default();
        s.auto_archive = true;
        let mut used = state(now - 400 * 86_400, now - 100 * 86_400, 5);
        used.pinned = true;
        assert_eq!(decide(now, &s, &used), Action::None);
        used.pinned = false;
        used.locked = true;
        assert_eq!(decide(now, &s, &used), Action::None);
    }

    #[test]
    fn a_disabled_skill_is_never_touched() {
        let now = 1_000_000_000;
        let mut s = CuratorSettings::default();
        s.auto_archive = true;
        let mut used = state(now - 400 * 86_400, now - 100 * 86_400, 5);
        used.enabled = false;
        assert_eq!(decide(now, &s, &used), Action::None);
        // 连「清除旧过期标记」也不做：停着就整条不管。
        used.stale = true;
        assert_eq!(decide(now, &s, &used), Action::None);
    }

    #[test]
    fn recent_activity_clears_an_old_stale_mark() {
        let now = 1_000_000_000;
        let s = CuratorSettings::default();
        let mut used = state(0, now - 86_400, 1);
        used.stale = true;
        assert_eq!(decide(now, &s, &used), Action::ClearStale);
    }

    #[test]
    fn a_run_marks_stale_archives_eligible_and_restores() {
        let t = TempDir::new("run");
        t.write("skills/old/SKILL.md", &skill("old"));
        t.write("skills/fresh/SKILL.md", &skill("fresh"));
        let roots = Roots::new(None, t.0.join("skills"));
        let db = t.db();
        {
            let conn = db.lock().unwrap();
            set_settings(
                &conn,
                CuratorSettings {
                    enabled: true,
                    stale_days: 1,
                    archive_days: 1,
                    auto_archive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        }

        // old：一年前用过一次（手工造账本）；fresh：刚刚被看到。
        let root = t.0.join("skills");
        skill_state::set_flags(&root, "old", None, None).unwrap();
        let mut old = skill_state::read(&root, "old");
        old.first_seen = skill_state::now() - 366 * 86_400;
        old.last_used = skill_state::now() - 366 * 86_400;
        old.use_count = 2;
        // 直接写文件：测试的是 run，不是 touch。
        std::fs::write(
            root.join(skill_state::STATE_DIR).join("old.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        skill_state::seed(&root, "fresh");

        let report = run(&db, &root).unwrap();
        assert_eq!(report.archived, 1, "只归档用过的 old");
        assert!(!root.join("old").exists());
        assert!(root.join("fresh").is_dir());

        let list = archived(&roots);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].dir_name, "old");
        assert_eq!(list[0].name, "old");
        assert!(list[0].archived_at.contains('-'));

        let restored = restore(&roots, Origin::Global, &list[0].archive_name).unwrap();
        assert_eq!(restored, "old");
        assert!(root.join("old").join("SKILL.md").is_file());
        assert!(archived(&roots).is_empty());
    }

    #[test]
    fn never_used_skills_are_only_marked_by_a_real_run() {
        let t = TempDir::new("never-used");
        t.write("skills/unused/SKILL.md", &skill("unused"));
        let root = t.0.join("skills");
        let db = t.db();
        {
            let conn = db.lock().unwrap();
            set_settings(
                &conn,
                CuratorSettings {
                    enabled: true,
                    stale_days: 1,
                    archive_days: 1,
                    auto_archive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        skill_state::set_flags(&root, "unused", None, None).unwrap();
        let mut unused = skill_state::read(&root, "unused");
        unused.first_seen = skill_state::now() - 366 * 86_400;
        std::fs::write(
            root.join(skill_state::STATE_DIR).join("unused.json"),
            serde_json::to_vec(&unused).unwrap(),
        )
        .unwrap();

        let report = run(&db, &root).unwrap();
        assert_eq!(report.archived, 0);
        assert_eq!(report.stale_marked, 1);
        assert!(root.join("unused").is_dir());
        assert!(skill_state::read(&root, "unused").stale);
    }

    #[test]
    fn external_restore_requires_the_managed_hint() {
        let t = TempDir::new("restore-external");
        t.write(
            "project/.agents/skills/deploy/SKILL.md",
            &skill("deploy"),
        );
        // 手工出现在 `.archive` 里的目录：没有托管快照，不替用户搬回去。
        t.write(
            "project/.agents/skills/.archive/manual-20261116-123456/SKILL.md",
            &skill("manual"),
        );
        let roots = Roots::new(
            Some(t.0.join("project")),
            t.0.join("app-data").join("skills"),
        );
        let root = roots.origin_dir(Origin::Agents).unwrap();
        let err = restore(&roots, Origin::Agents, "manual-20261116-123456").unwrap_err();
        assert!(err.contains("不是托管状态"));

        // 正常路径：托管 → 归档（带快照）→ 恢复，托管跟着回来。
        skill_state::set_managed(&root, "deploy", true).unwrap();
        skills::archive(&roots, Origin::Agents, "deploy").unwrap();
        let list = archived(&roots);
        let entry = list.iter().find(|e| e.dir_name == "deploy").unwrap();
        restore(&roots, Origin::Agents, &entry.archive_name).unwrap();
        assert!(skill_state::read(&root, "deploy").managed);
        assert!(
            !root
                .join("deploy")
                .join(skills::ARCHIVE_STATE_FILE)
                .exists(),
            "快照不能混进恢复后的技能目录"
        );
    }

    #[test]
    fn restore_refuses_to_overwrite() {
        let t = TempDir::new("restore-conflict");
        t.write(
            "skills/.archive/deploy-20261116-123456/SKILL.md",
            &skill("deploy"),
        );
        t.write("skills/deploy/SKILL.md", &skill("deploy"));
        let roots = Roots::new(None, t.0.join("skills"));
        let err = restore(&roots, Origin::Global, "deploy-20261116-123456").unwrap_err();
        assert!(err.contains("已经回来"));
        // 路径穿越也拒。
        assert!(restore(&roots, Origin::Global, "../x").is_err());
    }

    #[test]
    fn read_archived_returns_frontmatter_and_body() {
        let t = TempDir::new("read-archived");
        t.write(
            "skills/.archive/deploy-20261116-123456/SKILL.md",
            "---\nname: 部署\ndescription: 把服务推上去\n---\n\n正文第一行。\n",
        );
        let roots = Roots::new(None, t.0.join("skills"));
        let detail = read_archived(&roots, Origin::Global, "deploy-20261116-123456").unwrap();
        assert_eq!(detail.dir_name, "deploy");
        assert_eq!(detail.name, "部署");
        assert_eq!(detail.description, "把服务推上去");
        assert_eq!(detail.body.trim(), "正文第一行。");
        assert!(!detail.archived_at.is_empty());

        // 路径穿越和不存在都拒。
        assert!(read_archived(&roots, Origin::Global, "../x").is_err());
        assert!(read_archived(&roots, Origin::Global, "gone-20261116-123456").is_err());
    }

    #[test]
    fn delete_archived_removes_the_directory() {
        let t = TempDir::new("delete-archived");
        t.write(
            "skills/.archive/deploy-20261116-123456/SKILL.md",
            &skill("deploy"),
        );
        let roots = Roots::new(None, t.0.join("skills"));
        delete_archived(&roots, Origin::Global, "deploy-20261116-123456").unwrap();
        assert!(archived(&roots).is_empty());
        assert!(!t.0.join("skills/.archive/deploy-20261116-123456").exists());
        // 再删一次：这条已经不在了。
        assert!(delete_archived(&roots, Origin::Global, "deploy-20261116-123456").is_err());
    }

    #[test]
    fn external_archive_without_snapshot_cannot_be_deleted() {
        let t = TempDir::new("delete-external");
        // 手工出现在 `.archive` 里的目录：没有托管快照，不替用户删。
        t.write(
            "project/.agents/skills/.archive/manual-20261116-123456/SKILL.md",
            &skill("manual"),
        );
        let roots = Roots::new(
            Some(t.0.join("project")),
            t.0.join("app-data").join("skills"),
        );
        let err = delete_archived(&roots, Origin::Agents, "manual-20261116-123456").unwrap_err();
        assert!(err.contains("不是托管状态"));
        assert!(t
            .0
            .join("project/.agents/skills/.archive/manual-20261116-123456")
            .is_dir());

        // Kivai 在托管状态下产生的归档可以删。
        let root = roots.origin_dir(Origin::Agents).unwrap();
        t.write("project/.agents/skills/deploy/SKILL.md", &skill("deploy"));
        skill_state::set_managed(&root, "deploy", true).unwrap();
        skills::archive(&roots, Origin::Agents, "deploy").unwrap();
        let entry = archived(&roots)
            .into_iter()
            .find(|e| e.dir_name == "deploy")
            .unwrap();
        delete_archived(&roots, Origin::Agents, &entry.archive_name).unwrap();
        assert!(!root
            .join(skills::ARCHIVE_DIR)
            .join(&entry.archive_name)
            .exists());
    }
}
