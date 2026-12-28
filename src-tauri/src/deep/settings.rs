//! 深度AI 的两个设置：**开关**和**工作目录**。
//!
//! 存在已有的 `meta` 表里（`db::set_meta` / `get_meta`），不新开表：这两个值
//! 是「应用的设置」而不是「用户的数据」，跟 `last_memory_digest` 是同一类东西。
//!
//! ## 工作目录为什么在**存进去的时候**就校验
//!
//! 因为这是唯一能告诉用户「你打的这个路径不对」的时机。存的时候不校验的话，
//! 错误要等到第一句话问「我这儿有什么」、工具解析路径时才会浮出来——那时用户
//! 看到的是「AI 说它看不到任何文件」，而真正的原因是设置里那个路径打错了。
//! 校验放在这里，错就是设置面板里当场一句「没这个目录」。
//!
//! 反过来，**读出来的时候也校验**（[`workspace`] 返回 `Option`）：用户设完之后
//! 把那个目录删掉/改名/插了个 U 盘拔了，都是会发生的。那时候工具要拿到的是
//! 「没工作目录」而不是一个指向虚空的白名单根。

use super::paths::{self, Workspace};
use crate::db;
use crate::error::Result;
use crate::tools::catalog::ToolLoading;
use rusqlite::Connection;
use std::path::Path;

/// 开关。值 `"1"` = 开（界面上显示「已激活」），其余（含没有这一行）都是关。
const ENABLED_KEY: &str = "deep_ai_enabled";
/// 工作目录。空串和「没有这一行」都表示没设。
///
/// 键名是历史遗留的 `deep_ai_workspace`，定义在基础层 [`crate::db::WORKSPACE_META`]
/// ——基础对话也要用它来读项目说明（见 [`crate::db::session_root_dir`]）。
const WORKSPACE_KEY: &str = crate::db::WORKSPACE_META;
/// 首次安装时在「文档」下建出来的默认工作目录名。
const DEFAULT_WORKSPACE_DIR_NAME: &str = "KivaiWorkspace";
/// 做梦的开关。**默认开**（理由见 [`dreaming_enabled`]）。
const DREAM_KEY: &str = "deep_dream_enabled";
/// 工具按需加载的档位：`off` / `auto` / `on`。默认 `auto`。
const TOOL_LOADING_KEY: &str = "deep_tool_loading";
/// 会话并行开关。值 `"1"` = 开，其余（含没有这一行）都是关。
const PARALLEL_ENABLED_KEY: &str = "deep_parallel_enabled";
/// 并行上限。**关闭时就当 1**；没存过/存坏了按默认 3。
const PARALLEL_LIMIT_KEY: &str = "deep_parallel_limit";
/// 并行上限的默认值。用户 2026-11-15 定的：保守，本地模型并行会争显存。
const DEFAULT_PARALLEL_LIMIT: usize = 3;
/// 上限的合法范围。1 没有意义（那是关闭），9 以上默认不认——界面也不给。
const MIN_PARALLEL_LIMIT: usize = 2;
const MAX_PARALLEL_LIMIT: usize = 8;

/// 开关的**原始读取**。
///
/// 调用方应该是 [`crate::deep::enabled`] 而不是这里——那个函数才是「深度能力开不开」
/// 的唯一判断点（以后接激活码就在那儿接）。
///
/// **默认未激活**（没存过这一行 = 关）。2026-11-22 用户把界面上的滑动开关换成了
/// 钥匙图标：点一下激活（存 `"1"`），点带斜杠的钥匙回到未激活（存 `"0"`）。
/// 读写仍然是这个键，老库已经存过的值照常生效。
pub fn enabled_raw(conn: &Connection) -> bool {
    matches!(db::get_meta(conn, ENABLED_KEY), Ok(Some(v)) if v == "1")
}

pub fn set_enabled(conn: &Connection, on: bool) -> Result<()> {
    db::set_meta(conn, ENABLED_KEY, if on { "1" } else { "0" })
}

/// 做梦开不开。**只有显式存过 `"0"` 才是关**——没存过就是开。
///
/// 和上面那个开关默认值相反，是有意的：
///
/// - 深度AI 总开关默认未激活，激活之后 AI 才能用这一层的能力。那种能力必须用户主动给。
/// - 做梦默认开，因为它**只动应用自己攒的记忆**，不碰用户的文件；而且它外面还
///   裹着总开关（总开关没开，做梦根本不会被触发）。默认关着的话，用户激活了深度AI
///   却看不到记忆有任何变化，会以为这块功能没做——而「沉淀」这件事本身没有
///   需要用户授权的地方。
pub fn dreaming_enabled(conn: &Connection) -> bool {
    !matches!(db::get_meta(conn, DREAM_KEY), Ok(Some(v)) if v == "0")
}

pub fn set_dreaming_enabled(conn: &Connection, on: bool) -> Result<()> {
    db::set_meta(conn, DREAM_KEY, if on { "1" } else { "0" })
}

/// 工具按需加载的档位。没存过、或者存了个不认识的值，都按 `Auto`。
///
/// `Auto` 是默认值：工具少的时候它和 `Off` 一模一样（不出现索引、不出现
/// `kivai_load`），只有声明真的占了窗口的 10% 或工具数到 20 才启用。
/// 默认 `On` 会让简单会话平白多一次加载往返，默认 `Off` 则等于这个功能不存在。
pub fn tool_loading(conn: &Connection) -> ToolLoading {
    match db::get_meta(conn, TOOL_LOADING_KEY) {
        Ok(Some(raw)) => ToolLoading::from_str(&raw),
        _ => ToolLoading::Auto,
    }
}

pub fn set_tool_loading(conn: &Connection, mode: ToolLoading) -> Result<()> {
    db::set_meta(conn, TOOL_LOADING_KEY, mode.as_str())
}

/// 会话并行开关的**原始读取**（不判断深度AI 总开关）。
///
/// 生效值请用 [`effective_parallel_limit`]：那是「同时能跑几轮」的唯一判断点。
pub fn parallel_enabled_raw(conn: &Connection) -> bool {
    matches!(db::get_meta(conn, PARALLEL_ENABLED_KEY), Ok(Some(v)) if v == "1")
}

/// 并行上限的原始读取，clamp 到 2–8。没存过或存坏了按默认 3。
pub fn parallel_limit_raw(conn: &Connection) -> usize {
    db::get_meta(conn, PARALLEL_LIMIT_KEY)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_PARALLEL_LIMIT)
        .clamp(MIN_PARALLEL_LIMIT, MAX_PARALLEL_LIMIT)
}

/// 存并行开关和上限。上限在这里再 clamp 一次，界面上传来的越界值也收得住。
pub fn set_parallel(conn: &Connection, enabled: bool, limit: usize) -> Result<()> {
    db::set_meta(conn, PARALLEL_ENABLED_KEY, if enabled { "1" } else { "0" })?;
    let limit = limit.clamp(MIN_PARALLEL_LIMIT, MAX_PARALLEL_LIMIT);
    db::set_meta(conn, PARALLEL_LIMIT_KEY, &limit.to_string())
}

/// **同时能跑几轮**的唯一判断点。
///
/// 深度AI 关着、或并行开关关着，一律 1——和今天完全一样。库里存的上限原样保留，
/// 重新打开后按原值生效。
pub fn effective_parallel_limit(conn: &Connection) -> usize {
    if super::enabled(conn) && parallel_enabled_raw(conn) {
        parallel_limit_raw(conn)
    } else {
        1
    }
}

/// 存工作目录。`None` 或空白 = 清掉。
///
/// 返回**实际存下来的**那个路径（规范化之后、去掉了 `\\?\` 前缀的形式），
/// 让界面显示的就是真正生效的那个值——不做这一步的话，用户打
/// `E:\a\..\b\` 会原样显示，而他看不出来最后落在哪。
pub fn set_workspace(conn: &Connection, raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        // 清空不是「出错」，是明确的一个操作：文件工具从此不可用。存空串而不是
        // 删行——`set_meta` 本来就是 upsert，空串和没有这一行在读取那边等价。
        db::set_meta(conn, WORKSPACE_KEY, "")?;
        return Ok(None);
    };

    // 这一步会因为「没有这个目录」「这不是目录」「没权限」而失败，错的那句话
    // 直接给用户看（`Workspace::new` 就是照这个写的）。
    let ws = Workspace::new(Path::new(raw))?;
    let stored = paths::display(ws.root());
    db::set_meta(conn, WORKSPACE_KEY, &stored)?;
    Ok(Some(stored))
}

/// **首次安装**时给一个默认工作目录，并把它建出来。
///
/// 只在数据库是新建的（首次安装）时由 `lib.rs` 调用；更新安装和已经用过 Kivai 的
/// 电脑不会走到这里，用户原来的设置原样保留。
///
/// 这里再守一道：只有 `meta` 里**根本没有这一行**才写。用户主动清空时存的是空串
/// （[`set_workspace`] 的约定），读出来同样是 `None`，但这一行在——所以清空之后
/// 不会被默认值悄悄塞回来。
pub fn install_default_workspace(conn: &Connection, base: &Path) -> Result<Option<String>> {
    if db::get_meta(conn, WORKSPACE_KEY)?.is_some() {
        return Ok(workspace_raw(conn));
    }
    let dir = base.join(DEFAULT_WORKSPACE_DIR_NAME);
    std::fs::create_dir_all(&dir)?;
    set_workspace(conn, Some(&dir.to_string_lossy()))
}

/// 设置里存着的那个字符串（给界面显示用）。
pub fn workspace_raw(conn: &Connection) -> Option<String> {
    db::get_meta(conn, WORKSPACE_KEY)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 把设置还原成一个可用的工作目录（打不开就是 `None`）。
///
/// 现在**只有测试在用它**：真正决定「这一轮能不能动文件」的地方是 [`super::gate`]，
/// 那里还要按会话分辨项目目录。留着它是为了让设置本身的往返测试能直接验证
/// 「存进去的路径读回来还能用」。
#[cfg(test)]
pub fn workspace(conn: &Connection) -> Option<Workspace> {
    let raw = workspace_raw(conn)?;
    Workspace::new(Path::new(&raw)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 一个真的 SQLite 文件。用内存库不行——`db::open` 是照文件开的。
    struct TempDb {
        dir: PathBuf,
        db: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-deepset-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db: dir.join("kivai.db"),
                dir,
            }
        }
        fn conn(&self) -> Connection {
            db::open(&self.db).unwrap()
        }
        fn dir_in(&self, rel: &str) -> PathBuf {
            let p = self.dir.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            p
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 数据库本身的默认状态：未激活，没有工作目录。
    ///
    /// 默认不替用户挑目录这条仍然管**设置这一层**；首次安装那个默认值由
    /// [`install_default_workspace`] 显式写入（用户 2026-10-29 定的），不在
    /// `db::open` 里偷偷做——更新安装和老库不能凭空多出一个工作目录。
    #[test]
    fn the_default_is_off_with_no_workspace() {
        let t = TempDb::new("default");
        let conn = t.conn();
        assert!(!enabled_raw(&conn), "默认必须是未激活的");
        assert_eq!(workspace_raw(&conn), None, "默认不能有工作目录");
        assert!(workspace(&conn).is_none());
    }

    /// 并行默认关、上限默认 3；深度AI 未激活时生效值恒为 1。
    #[test]
    fn parallel_defaults_and_effective_limit() {
        let t = TempDb::new("parallel-default");
        let conn = t.conn();

        assert!(!parallel_enabled_raw(&conn), "并行默认必须是关的");
        assert_eq!(parallel_limit_raw(&conn), 3, "默认上限 3");

        set_parallel(&conn, true, 5).unwrap();
        assert!(parallel_enabled_raw(&conn));
        assert_eq!(parallel_limit_raw(&conn), 5);
        assert_eq!(
            effective_parallel_limit(&conn),
            1,
            "深度AI 未激活时并行不生效"
        );

        set_enabled(&conn, true).unwrap();
        assert_eq!(effective_parallel_limit(&conn), 5);

        set_parallel(&conn, false, 5).unwrap();
        assert_eq!(effective_parallel_limit(&conn), 1, "关并行 = 上限 1");
        assert_eq!(parallel_limit_raw(&conn), 5, "关的时候原值仍要保留");
    }

    /// 上限越界会被收进 2–8，存坏了按默认 3。
    #[test]
    fn parallel_limit_is_clamped() {
        let t = TempDb::new("parallel-clamp");
        let conn = t.conn();

        set_parallel(&conn, true, 0).unwrap();
        assert_eq!(parallel_limit_raw(&conn), 2);
        set_parallel(&conn, true, 99).unwrap();
        assert_eq!(parallel_limit_raw(&conn), 8);

        db::set_meta(&conn, PARALLEL_LIMIT_KEY, "三个").unwrap();
        assert_eq!(parallel_limit_raw(&conn), 3);
        db::set_meta(&conn, PARALLEL_LIMIT_KEY, "-2").unwrap();
        assert_eq!(parallel_limit_raw(&conn), 3);
    }

    #[test]
    fn the_switch_round_trips() {
        let t = TempDb::new("switch");
        let conn = t.conn();
        set_enabled(&conn, true).unwrap();
        assert!(enabled_raw(&conn));
        set_enabled(&conn, false).unwrap();
        assert!(!enabled_raw(&conn));
    }

    /// 工作目录存下来的是**规范化之后**的形式：结尾的斜杠、`..`、大小写都被
    /// 抹平了。用户下次打开设置看到的就是真正生效的那个路径。
    #[test]
    fn the_workspace_is_stored_normalized() {
        let t = TempDb::new("norm");
        let real = t.dir_in("proj");
        let conn = t.conn();

        let messy = format!("{}\\sub\\..\\", real.to_string_lossy());
        std::fs::create_dir_all(real.join("sub")).unwrap();

        let stored = set_workspace(&conn, Some(&messy)).unwrap().unwrap();
        assert!(!stored.contains(".."), "存下来的是规范化之后的：{stored}");
        assert!(!stored.ends_with('\\'), "结尾斜杠要去掉：{stored}");
        assert_eq!(workspace_raw(&conn).as_deref(), Some(stored.as_str()));

        let ws = workspace(&conn).expect("存完就该能用");
        assert_eq!(ws.root(), std::fs::canonicalize(&real).unwrap());
    }

    /// 打错一个路径要当场报错，而且要说人话——这是这个设置项唯一能帮上忙的时机。
    #[test]
    fn a_typo_is_rejected_at_save_time_with_a_readable_message() {
        let t = TempDb::new("typo");
        let conn = t.conn();
        let missing = t.dir.join("并没有这个目录");
        let e = set_workspace(&conn, Some(&missing.to_string_lossy()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("并没有这个目录"), "要说清是哪个路径：{e}");
        assert!(!e.contains("os error"), "别漏出系统错误码：{e}");

        // 失败了就不能留下半个设置
        assert_eq!(workspace_raw(&conn), None, "存失败不该留下设置");

        // 指到一个文件上也要拒
        let f = t.dir.join("a.txt");
        std::fs::write(&f, "x").unwrap();
        assert!(set_workspace(&conn, Some(&f.to_string_lossy())).is_err());
    }

    /// 清空是明确的「不要工作目录」，不是错误。
    #[test]
    fn clearing_is_allowed_and_means_no_workspace() {
        let t = TempDb::new("clear");
        let real = t.dir_in("proj");
        let conn = t.conn();

        set_workspace(&conn, Some(&real.to_string_lossy())).unwrap();
        assert!(workspace(&conn).is_some());

        for empty in [None, Some(""), Some("   ")] {
            assert_eq!(set_workspace(&conn, empty).unwrap(), None);
            assert!(workspace(&conn).is_none(), "清空之后就不该有工作目录");
        }
    }

    /// 设完之后目录没了：读出来要变成「没有工作目录」，而不是一个指向虚空的白名单。
    #[test]
    fn a_workspace_that_disappeared_reads_as_none() {
        let t = TempDb::new("gone");
        let real = t.dir_in("proj");
        let conn = t.conn();
        set_workspace(&conn, Some(&real.to_string_lossy())).unwrap();

        std::fs::remove_dir_all(&real).unwrap();
        assert!(
            workspace(&conn).is_none(),
            "目录没了就该报「没有工作目录」，不能给一个假的根"
        );
        // 但设置里那个字符串还在——界面据此显示「你设的 X 现在打不开」
        assert!(workspace_raw(&conn).is_some());
    }

    /// 首次安装：在给定的父目录下建 `KivaiWorkspace`，并把它存成工作目录。
    #[test]
    fn a_fresh_install_creates_and_stores_the_default_workspace() {
        let t = TempDb::new("install-default");
        let conn = t.conn();
        let base = t.dir_in("base");

        let stored = install_default_workspace(&conn, &base)
            .unwrap()
            .expect("首次安装要存进一个工作目录");

        let expected = base.join(DEFAULT_WORKSPACE_DIR_NAME);
        assert!(expected.is_dir(), "默认目录要真的建出来");
        assert_eq!(workspace_raw(&conn).as_deref(), Some(stored.as_str()));
        assert_eq!(
            std::fs::canonicalize(&expected).unwrap(),
            std::fs::canonicalize(&stored).unwrap()
        );
    }

    /// 更新安装/老用户：已经存过工作目录就一个字节都不动，默认目录也不建。
    #[test]
    fn installing_the_default_never_overwrites_an_existing_choice() {
        let t = TempDb::new("install-keep");
        let conn = t.conn();
        let base = t.dir_in("base");
        let chosen = t.dir_in("chosen");
        set_workspace(&conn, Some(&chosen.to_string_lossy())).unwrap();
        let before = workspace_raw(&conn);

        let stored = install_default_workspace(&conn, &base).unwrap();

        assert_eq!(stored, before, "已有的设置要原样返回");
        assert_eq!(workspace_raw(&conn), before, "已有的设置要原样保留");
        assert!(
            !base.join(DEFAULT_WORKSPACE_DIR_NAME).exists(),
            "不该在更新安装时建默认目录"
        );
    }

    /// 用户主动清空（存的是空串）之后，默认值也不能被悄悄塞回来。
    #[test]
    fn an_explicitly_cleared_workspace_is_not_refilled_by_the_default() {
        let t = TempDb::new("install-cleared");
        let conn = t.conn();
        let base = t.dir_in("base");
        set_workspace(&conn, None).unwrap();

        assert_eq!(install_default_workspace(&conn, &base).unwrap(), None);
        assert_eq!(workspace_raw(&conn), None, "清空就是清空");
        assert!(!base.join(DEFAULT_WORKSPACE_DIR_NAME).exists());
    }
}
