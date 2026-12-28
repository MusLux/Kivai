//! 每个技能的一点点运行期状态：启用还是停用、用过几次、上次什么时候用、
//! 有没有被固定/锁定、有没有被技能维护标成过期。
//!
//! ## 为什么放在技能根目录的 `.state/` 里，而不是数据库
//!
//! 技能的「身份」是**目录本身**：用户可以把一条技能连同 `references/` 一起复制到
//! 另一个项目、整目录备份、或者手工挪走。状态跟着技能目录走，这些动作都不会让
//! 账本和技能对不上；放进数据库就得再维护一张「路径 → 状态」的表，路径一变就
//! 成了孤儿行。
//!
//! 文件就是 `<技能根>/.state/<目录名>.json`，和 `.drafts` / `.archive` / `.history`
//! 一样是点开头的，扫描时不认作技能。`skill_state` 不依赖 SQLite，所以模型读技能
//! 的那条路径（`kivai_skill` 的工具）也能直接记一笔，不用把数据库句柄一路传进工具。
//!
//! ## 写的时候不抛错
//!
//! 记使用次数、标过期都是**附属动作**：写失败不该让「读技能」失败，也不该让技能
//! 维护整趟停下来。只有用户点「固定 / 锁定」这种明确操作才把错误报回去。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// 状态文件所在的目录（相对技能根）。
pub const STATE_DIR: &str = ".state";

/// 一条技能的运行期状态。时间都是 Unix 秒。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillState {
    /// 用户启用 / 停用（2026-11-23）。
    ///
    /// 停用 = 技能还在原地、状态和使用记录都不清，但不进提示词索引，模型看
    /// 不到也调不到。老状态文件没有这个字段，按开启算；只有托管技能能改它。
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// 固定在列表顶上（这里只表示语义：技能维护不会动它）。
    #[serde(default)]
    pub pinned: bool,
    /// 锁定：模型不能写这条技能（草稿也不许覆盖它）。用户自己仍然能编辑。
    #[serde(default)]
    pub locked: bool,
    /// 项目自带技能（`.agents`）是否交给 Kivai 维护。
    ///
    /// 默认 `false`：Kivai 不自动维护、不改、也不在编辑器里让改。用户在编辑器
    /// 里逐条打开之后才变成 `true`。`.kivai` 和全局技能本来就归 Kivai 管，
    /// 不靠这个标记（见 `skills::managed_by`）。
    #[serde(default)]
    pub managed: bool,
    /// 第一次被看到的时间。技能维护用它给「从来没用过」的技能起算。
    #[serde(default)]
    pub first_seen: i64,
    /// 最后一次被模型**读取**的时间。0 = 从没用过。
    #[serde(default)]
    pub last_used: i64,
    /// 被模型读取的次数。
    #[serde(default)]
    pub use_count: u64,
    /// 技能维护标的过期标记。用过一次就清掉。
    #[serde(default)]
    pub stale: bool,
}

fn enabled_by_default() -> bool {
    true
}

/// `SkillState::default()` 必须是「开着的新技能」：读不到状态文件、测试里
/// 直接造一份，都按启用处理。
impl Default for SkillState {
    fn default() -> Self {
        Self {
            enabled: true,
            pinned: false,
            locked: false,
            managed: false,
            first_seen: 0,
            last_used: 0,
            use_count: 0,
            stale: false,
        }
    }
}

impl SkillState {
    /// 过期判断的基准时间：用过就用最后一次使用，没用过就从第一次看到算起。
    ///
    /// 这样「刚放进来的技能」不会因为 `last_used = 0` 一上来就被判成过期。
    pub fn activity_at(&self) -> i64 {
        self.last_used.max(self.first_seen)
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn state_path(root: &Path, dir_name: &str) -> PathBuf {
    root.join(STATE_DIR).join(format!("{dir_name}.json"))
}

/// 进程内串行化「读 → 改 → 写」：两个并发的工具调用不会把对方的计数覆盖掉。
static STATE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    STATE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 读状态。没有文件、文件读坏了，都当成「全新」返回，不报错。
pub fn read(root: &Path, dir_name: &str) -> SkillState {
    let Ok(raw) = std::fs::read_to_string(state_path(root, dir_name)) else {
        return SkillState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn write(root: &Path, dir_name: &str, state: &SkillState) -> std::io::Result<()> {
    let path = state_path(root, dir_name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let raw = serde_json::to_vec_pretty(state)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    super::skills::write_atomic(&path, &raw)
}

/// 第一次看到这条技能时播种 `first_seen`。已经有状态就原样返回。
pub fn seed(root: &Path, dir_name: &str) -> SkillState {
    let _guard = lock();
    let mut state = read(root, dir_name);
    if state.first_seen <= 0 {
        state.first_seen = now();
        let _ = write(root, dir_name, &state);
    }
    state
}

/// 模型读了一次这条技能。写失败就默默地算了。
pub fn touch(root: &Path, dir_name: &str) {
    let _guard = lock();
    let mut state = read(root, dir_name);
    let at = now();
    if state.first_seen <= 0 {
        state.first_seen = at;
    }
    state.last_used = at;
    state.use_count = state.use_count.saturating_add(1);
    state.stale = false;
    let _ = write(root, dir_name, &state);
}

/// 用户改了固定 / 锁定。返回改完之后的状态；写不进去就报错。
pub fn set_flags(
    root: &Path,
    dir_name: &str,
    pinned: Option<bool>,
    locked: Option<bool>,
) -> Result<SkillState, String> {
    let _guard = lock();
    let mut state = read(root, dir_name);
    if state.first_seen <= 0 {
        state.first_seen = now();
    }
    if let Some(pinned) = pinned {
        state.pinned = pinned;
    }
    if let Some(locked) = locked {
        state.locked = locked;
    }
    write(root, dir_name, &state)
        .map_err(|error| format!("保存技能状态失败：{error}"))?;
    Ok(state)
}

/// 用户打开 / 关掉一条技能（2026-11-23）。
///
/// 只写状态文件，不动技能目录、不清使用账本：关掉之后再打开，还是原来那条。
/// 只有托管技能能走到这里（判据在 `skills::require_managed`），未托管的
/// `.agents` 技能没有状态文件，也就没有「停用」这回事。
pub fn set_enabled(
    root: &Path,
    dir_name: &str,
    enabled: bool,
) -> Result<SkillState, String> {
    let _guard = lock();
    let mut state = read(root, dir_name);
    if state.first_seen <= 0 {
        state.first_seen = now();
    }
    state.enabled = enabled;
    write(root, dir_name, &state)
        .map_err(|error| format!("保存技能状态失败：{error}"))?;
    Ok(state)
}

/// 用户逐条决定项目自带技能要不要交给 Kivai 维护。
///
/// 从「不托管」切到「托管」时把 `first_seen` / `last_used` 都改成现在、清掉旧的
/// 过期标记：维护从这一刻开始算，不会因为之前被读过（或早就存在）一打开托管就被
/// 判成过期、甚至下一轮直接归档。`use_count` 保留，只用来说明历史使用次数。
///
/// 取消托管时**删掉状态文件**：未托管的状态就是「没有文件」，不能让 `.agents` 里
/// 留着一个 `managed: false` 的账本——那既没有用途，也会让人以为 Kivai 还在管它。
/// 停用 / 固定 / 锁定都是托管期间才有的标记，跟着一起清掉（重新托管按开启算）。
pub fn set_managed(
    root: &Path,
    dir_name: &str,
    managed: bool,
) -> Result<SkillState, String> {
    let _guard = lock();
    let mut state = read(root, dir_name);
    if !managed {
        match std::fs::remove_file(state_path(root, dir_name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("保存技能状态失败：{error}"));
            }
        }
        return Ok(SkillState::default());
    }
    if !state.managed {
        let at = now();
        state.first_seen = at;
        state.last_used = at;
    }
    state.managed = true;
    state.stale = false;
    write(root, dir_name, &state)
        .map_err(|error| format!("保存技能状态失败：{error}"))?;
    Ok(state)
}

/// 技能改名或换根时把状态文件一起搬走。
///
/// 固定/锁定/使用账本/托管标记都靠这个文件；不搬的话，搬到全局再搬回来就成了
/// 一条「全新」的技能（托管标记也丢了）。源文件不存在就不写目标文件。
pub fn relocate(
    old_root: &Path,
    old_name: &str,
    new_root: &Path,
    new_name: &str,
) -> Result<(), String> {
    let old_path = state_path(old_root, old_name);
    if !old_path.is_file() {
        return Ok(());
    }
    let new_path = state_path(new_root, new_name);
    // 大小写改名：Windows 上两个路径指向同一个文件，搬了反而会把自己删掉。
    if old_path.exists() && new_path.exists() {
        if let (Ok(a), Ok(b)) = (
            std::fs::canonicalize(&old_path),
            std::fs::canonicalize(&new_path),
        ) {
            if a == b {
                return Ok(());
            }
        }
    }
    let raw = std::fs::read(&old_path).map_err(|error| format!("读技能状态失败：{error}"))?;
    if let Some(parent) = new_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("保存技能状态失败：{error}"))?;
    }
    super::skills::write_atomic(&new_path, &raw)
        .map_err(|error| format!("保存技能状态失败：{error}"))?;
    if old_path != new_path {
        std::fs::remove_file(&old_path).map_err(|error| format!("清理旧技能状态失败：{error}"))?;
    }
    Ok(())
}

/// 技能维护改过期标记。
pub fn set_stale(root: &Path, dir_name: &str, stale: bool) -> Result<(), String> {
    let _guard = lock();
    let mut state = read(root, dir_name);
    if state.first_seen <= 0 {
        state.first_seen = now();
    }
    state.stale = stale;
    write(root, dir_name, &state)
        .map_err(|error| format!("保存技能状态失败：{error}"))
}

/// 技能被归档后清掉状态：恢复回来是一条「新看到的」技能，重新起算。
pub fn clear(root: &Path, dir_name: &str) {
    let _guard = lock();
    let _ = std::fs::remove_file(state_path(root, dir_name));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-skill-state-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_missing_state_reads_as_fresh() {
        let dir = TempDir::new("fresh");
        let state = read(&dir.0, "deploy");
        assert_eq!(state.use_count, 0);
        assert!(state.enabled, "读不到状态就是开着的新技能");
        assert!(!state.pinned && !state.locked && !state.stale);
        assert_eq!(state.activity_at(), 0);
    }

    #[test]
    fn an_old_state_file_without_enabled_counts_as_on() {
        let dir = TempDir::new("legacy");
        std::fs::create_dir_all(dir.0.join(STATE_DIR)).unwrap();
        std::fs::write(
            dir.0.join(STATE_DIR).join("deploy.json"),
            r#"{"pinned":true}"#,
        )
        .unwrap();
        let state = read(&dir.0, "deploy");
        assert!(state.enabled, "老状态文件没有这个字段，按开启算");
        assert!(state.pinned);
    }

    #[test]
    fn disabling_round_trips_without_clobbering_usage() {
        let dir = TempDir::new("toggle");
        touch(&dir.0, "deploy");
        let state = set_enabled(&dir.0, "deploy", false).unwrap();
        assert!(!state.enabled);
        let again = read(&dir.0, "deploy");
        assert!(!again.enabled);
        assert_eq!(again.use_count, 1, "停用不能把使用账本清掉");
        assert!(set_enabled(&dir.0, "deploy", true).unwrap().enabled);
    }

    #[test]
    fn touch_counts_and_clears_stale() {
        let dir = TempDir::new("touch");
        assert_eq!(set_flags(&dir.0, "deploy", None, None).unwrap().first_seen > 0, true);
        set_stale(&dir.0, "deploy", true).unwrap();
        assert!(read(&dir.0, "deploy").stale);

        touch(&dir.0, "deploy");
        touch(&dir.0, "deploy");
        let state = read(&dir.0, "deploy");
        assert_eq!(state.use_count, 2);
        assert!(state.last_used > 0);
        assert!(!state.stale, "用过一次就不算过期了");
    }

    #[test]
    fn opting_in_restarts_the_clock() {
        let dir = TempDir::new("opt-in");
        // 很久以前读过一次：账本里留着旧的时间。
        let mut old = SkillState::default();
        old.first_seen = now() - 400 * 86_400;
        old.last_used = now() - 400 * 86_400;
        old.use_count = 3;
        write(&dir.0, "deploy", &old).unwrap();

        let state = set_managed(&dir.0, "deploy", true).unwrap();
        assert!(state.managed);
        assert!(
            state.activity_at() > now() - 5,
            "刚打开托管，维护应该从这一刻起算，而不是沿用旧的使用时间"
        );
        assert_eq!(state.use_count, 3, "历史使用次数不清零");
    }

    #[test]
    fn cancelling_managed_removes_the_state_file() {
        let dir = TempDir::new("cancel");
        set_managed(&dir.0, "deploy", true).unwrap();
        assert!(state_path(&dir.0, "deploy").exists());
        let state = set_managed(&dir.0, "deploy", false).unwrap();
        assert!(!state.managed);
        assert!(
            !state_path(&dir.0, "deploy").exists(),
            "未托管就不该在 .agents 里留下账本"
        );
        // 再取消一次也不报错。
        assert!(set_managed(&dir.0, "deploy", false).is_ok());
    }

    #[test]
    fn flags_round_trip_and_do_not_clobber_usage() {
        let dir = TempDir::new("flags");
        touch(&dir.0, "deploy");
        let state = set_flags(&dir.0, "deploy", Some(true), Some(true)).unwrap();
        assert!(state.pinned && state.locked);
        let again = read(&dir.0, "deploy");
        assert_eq!(again.use_count, 1, "改固定/锁定不能把使用账本清掉");
        assert!(again.first_seen > 0);
    }

    #[test]
    fn clearing_removes_the_file() {
        let dir = TempDir::new("clear");
        touch(&dir.0, "deploy");
        assert!(dir.0.join(STATE_DIR).join("deploy.json").is_file());
        clear(&dir.0, "deploy");
        assert_eq!(read(&dir.0, "deploy").use_count, 0);
    }

    #[test]
    fn first_sight_seeds_only_once() {
        let dir = TempDir::new("seed");
        let first = seed(&dir.0, "deploy").first_seen;
        assert!(first > 0);
        let second = seed(&dir.0, "deploy").first_seen;
        assert_eq!(first, second);
    }
}
