//! 项目：深度AI 里「一个目录 + 一组会话」的容器。
//!
//! ## 项目目录就是工作目录
//!
//! 挂在项目下的会话，**有效工作目录是项目目录**，不是设置里那个全局工作目录。
//! 门禁按会话解析（见 [`super::gate::check`]），这里只负责回答「这条会话属于哪个
//! 项目、那个项目现在能不能用」。
//!
//! ## 归档不是删除
//!
//! - 归档：给 `projects.archived_at` 打上时间戳，会话和消息一行不删。归档项目
//!   从正常列表里消失，只能在项目栏（视图选「显示归档项目」）里看和恢复；期间
//!   **不能修改**（不能改名、改目录、新建会话、发消息）。
//! - 删除：项目、项目下的会话、消息**一起硬删**，磁盘上的文件不碰。
//!
//! 归档完全由用户显式触发，不存在「自动归档」；所以归档不会自己变大。
//!
//! ## 路径校验的时机
//!
//! 和 [`super::settings`] 里的工作目录同一条规矩：**存的时候**用 [`Workspace::new`]
//! 校验（这是唯一能当场告诉用户「这个目录不对」的时机），**读的时候**再校验一次
//! （目录可能事后被删/改名/拔盘）。读的时候打不开，门禁给 `Broken`，不会悄悄
//! 回落到全局工作目录——那等于把权限放大到用户没选的范围。

use super::paths::{self, Workspace};
use crate::db;
use crate::domain::Session;
use crate::error::{fail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::Path;

/// 一个项目，给界面用。
///
/// `path_ok` 是**每次读列表时现算**的，不落库：用户昨天把目录挪走了，今天打开
/// 侧边栏就该看到失效标记，而不是停在创建那天的样子。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    /// 规范化之后的绝对路径，和设置里的工作目录同一个形状。
    pub path: String,
    /// 非空 = 已归档。正常列表不会返回归档项目。
    pub archived_at: Option<i64>,
    pub created_at: i64,
    /// 这个目录现在打不打得到。
    pub path_ok: bool,
    /// 项目下有多少条会话（项目栏和确认框显示用）。
    pub session_count: usize,
}

fn clean_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return fail("项目名称不能是空的。");
    }
    Ok(name.to_string())
}

/// 校验并规范化项目目录。错误直接给用户看（`Workspace::new` 就是这么写的）。
fn clean_path(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return fail("还没指定项目目录。");
    }
    let ws = Workspace::new(Path::new(raw))?;
    Ok(paths::display(ws.root()))
}

/// 建项目、改名、改目录、归档只允许发生在**在建项目**上。
///
/// 归档项目是只读记录（用户 2026-10-22 定的），唯一的操作是恢复。
pub(super) fn ensure_active(conn: &Connection, id: &str) -> Result<()> {
    let archived: Option<Option<i64>> = conn
        .query_row(
            "SELECT archived_at FROM projects WHERE id = ?1",
            params![id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?;
    match archived {
        None => fail("这个项目不见了。"),
        Some(Some(_)) => {
            fail("这个项目已归档，是只读记录。要修改，先在侧边栏项目栏里把它恢复为在建项目。")
        }
        Some(None) => Ok(()),
    }
}

pub fn create(conn: &Connection, name: &str, path: &str) -> Result<Project> {
    let name = clean_name(name)?;
    let path = clean_path(path)?;
    let id = db::new_id();
    let now = db::now_ms();
    conn.execute(
        "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, NULL, ?4, ?4)",
        params![id, name, path, now],
    )?;
    // 内置子 Agent 默认应用到所有项目（包括之后新建的）。
    crate::deep::supervisor::builtin::link_new_project(conn, &id)?;
    Ok(Project {
        id,
        name,
        path,
        archived_at: None,
        created_at: now,
        path_ok: true,
        session_count: 0,
    })
}

/// 按 id 取项目目录。技能管理侧栏会跨项目操作，需要用它把 `projectId`
/// 解析回项目根；找不到就明确报错，不猜一个目录。
pub fn path(conn: &Connection, id: &str) -> Result<String> {
    let path: Option<String> = conn
        .query_row(
            "SELECT path FROM projects WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    match path {
        Some(path) => Ok(path),
        None => fail("这个项目不见了。"),
    }
}

pub fn list(conn: &Connection, archived: bool) -> Result<Vec<Project>> {
    let (filter, order) = if archived {
        ("p.archived_at IS NOT NULL", "p.archived_at DESC")
    } else {
        ("p.archived_at IS NULL", "p.created_at ASC")
    };
    let sql = format!(
        "SELECT p.id, p.name, p.path, p.archived_at, p.created_at,
                (SELECT COUNT(*) FROM sessions s
                 WHERE s.project_id = p.id AND s.kind = 'chat')
         FROM projects p
         WHERE {filter}
         ORDER BY {order}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        let path: String = r.get(2)?;
        Ok(Project {
            id: r.get(0)?,
            name: r.get(1)?,
            path_ok: Workspace::new(Path::new(&path)).is_ok(),
            path,
            archived_at: r.get(3)?,
            created_at: r.get(4)?,
            session_count: r.get::<_, i64>(5)? as usize,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn rename(conn: &Connection, id: &str, name: &str) -> Result<()> {
    ensure_active(conn, id)?;
    let name = clean_name(name)?;
    conn.execute(
        "UPDATE projects SET name = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, name, db::now_ms()],
    )?;
    Ok(())
}

pub fn set_path(conn: &Connection, id: &str, path: &str) -> Result<()> {
    ensure_active(conn, id)?;
    let path = clean_path(path)?;
    conn.execute(
        "UPDATE projects SET path = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, path, db::now_ms()],
    )?;
    Ok(())
}

pub fn archive(conn: &Connection, id: &str) -> Result<()> {
    ensure_active(conn, id)?;
    conn.execute(
        "UPDATE projects SET archived_at = ?2, updated_at = ?2 WHERE id = ?1",
        params![id, db::now_ms()],
    )?;
    Ok(())
}

pub fn restore(conn: &Connection, id: &str) -> Result<()> {
    let archived: Option<Option<i64>> = conn
        .query_row(
            "SELECT archived_at FROM projects WHERE id = ?1",
            params![id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?;
    match archived {
        None => fail("这个项目不见了。"),
        Some(None) => fail("这个项目本来就是在建项目，不用恢复。"),
        Some(Some(_)) => {
            conn.execute(
                "UPDATE projects SET archived_at = NULL, updated_at = ?2 WHERE id = ?1",
                params![id, db::now_ms()],
            )?;
            Ok(())
        }
    }
}

/// 硬删：项目 + 会话 + 消息。**磁盘文件不动。**
///
/// 归档项目不走这里——用户 2026-10-22 定的是归档里没有「彻底删除」，只能恢复。
#[cfg(test)]
pub fn delete(conn: &Connection, id: &str) -> Result<()> {
    ensure_active(conn, id)?;
    db::delete_project_data(conn, id)
}

/// 和 [`delete`] 一样，但把要删的工具结果文件/会话目录交回给命令层，
/// 等数据库事务提交之后再删磁盘。
pub fn delete_with_cleanup(conn: &Connection, id: &str) -> Result<db::ToolFileCleanup> {
    ensure_active(conn, id)?;
    db::delete_project_data_with_cleanup(conn, id)
}

/// 项目下的全部会话，**包括归档项目**（项目栏只读查看用）。
pub fn sessions(conn: &Connection, project_id: &str) -> Result<Vec<Session>> {
    db::list_sessions_of_project(conn, project_id)
}

/// 在**在建项目**下新建一条会话。归档项目只读，不许再挂新会话。
pub fn create_session(conn: &Connection, project_id: &str) -> Result<Session> {
    ensure_active(conn, project_id)?;
    db::create_session(conn, Some(project_id), None, None)
}

/// 把一条**已有**会话挂到在建项目下：只改归属，不动消息。
///
/// 用在输入框「＋ → 项目」这条路上：用户聊到一半新建了一个项目，接下来这几句
/// 就该在那个目录里干活。不这么做的话，要么把当前会话留在原地（项目是空的），
/// 要么换一条新会话（用户刚才那几句从眼前消失）——两种都不是他要的。
///
/// 归档项目里的会话拒绝：那是只读记录，先恢复项目再挪（和归档项目其他写操作同一条规矩）。
pub fn attach_session(conn: &Connection, project_id: &str, session_id: &str) -> Result<()> {
    ensure_active(conn, project_id)?;
    let row: Option<(Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT s.project_id, p.archived_at
             FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((_, archived_at)) = row else {
        return fail("这条会话不见了。");
    };
    if archived_at.is_some() {
        return fail("这条会话在归档项目里，是只读记录。先恢复那个项目，再挪它。");
    }
    conn.execute(
        "UPDATE sessions SET project_id = ?1, updated_at = ?2 WHERE id = ?3",
        params![project_id, db::now_ms(), session_id],
    )?;
    Ok(())
}

/// 这条会话是不是挂在某个项目下——**只回答有没有，不读项目目录**。
///
/// 门禁用它来决定「要不要因为深度AI 关着而直接拒绝」。2026-10-28 之后项目仍然
/// 属于深度AI，而项目目录也是那一层的内容：开关关着的时候，连它叫什么都不该读
/// （和未分组会话相反——工作目录已经是基础功能了）。
///
/// 找不到这条会话时和 [`dir_for_session`] 一样报错，不猜「没有项目」。
pub fn is_under_project(conn: &Connection, session_id: &str) -> Result<bool> {
    let row: Option<Option<String>> = conn
        .query_row(
            "SELECT project_id FROM sessions WHERE id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()?;
    match row {
        Some(project_id) => Ok(project_id.is_some()),
        None => fail("这个会话不见了。"),
    }
}

/// 这条会话所属的**在建项目** id；未分组或项目已归档时是 `None`。
///
/// 和 [`is_under_project`] 的区别：那个只回答「挂没挂项目」，用来决定深度AI 关着
/// 时要不要直接拒绝；这个要拿 id 去读项目里的东西（子 Agent 定义），所以归档项目
/// 返回 `None`——归档是只读记录，那边的功能不该出现在这一轮里。
///
/// 会话找不到、或者挂着 `project_id` 却没有项目行时**报错**，不悄悄当成未分组：
/// 猜错的后果是往一个不属于它的项目里塞工具。
pub fn active_id_for_session(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT s.project_id, p.id, p.archived_at
             FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((project_id, id, archived_at)) = row else {
        return fail("这个会话不见了。");
    };
    if project_id.is_none() {
        return Ok(None);
    }
    let Some(id) = id else {
        return fail("这个会话所属的项目不见了。");
    };
    Ok((archived_at.is_none()).then_some(id))
}

/// 这条会话的有效工作目录：项目目录；未分组会话返回 `None`，由门禁回落到设置。
///
/// **归档项目直接报错**，不是返回 `None`——返回 `None` 会让门禁回落到全局工作
/// 目录，等于让一个只读的归档会话拿到设置里那个目录的权限。失败要往收紧的方向走。
/// 项目行丢了（数据被手改过）同样报错，不回落到全局。
pub fn dir_for_session(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT s.project_id, p.path, p.archived_at
             FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((project_id, path, archived_at)) = row else {
        return fail("这个会话不见了。");
    };
    if project_id.is_none() {
        return Ok(None);
    }
    // 会话上挂着 project_id，却找不到对应的项目行。
    if path.is_none() {
        return fail("这个会话所属的项目不见了。");
    }
    if archived_at.is_some() {
        return fail("这个项目已归档，是只读记录。要接着聊，先在侧边栏项目栏里把它恢复为在建项目。");
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-project-test-{tag}-{}.sqlite",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&p);
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn real_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-project-dir-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn a_project_needs_a_name_and_an_existing_directory() {
        let tmp = TempDb::new("create");
        let conn = db::open(tmp.path()).unwrap();
        let dir = real_dir("create");

        assert!(create(&conn, "  ", &dir.to_string_lossy()).is_err());
        assert!(create(&conn, "项目", r"C:\没有这个目录\definitely").is_err());

        let p = create(&conn, " 演示项目 ", &dir.to_string_lossy()).unwrap();
        assert_eq!(p.name, "演示项目");
        assert!(p.path_ok);
        assert!(p.archived_at.is_none());
    }

    #[test]
    fn archiving_hides_sessions_and_restoring_brings_them_back() {
        let tmp = TempDb::new("archive");
        let conn = db::open(tmp.path()).unwrap();
        let dir = real_dir("archive");
        let p = create(&conn, "项目", &dir.to_string_lossy()).unwrap();
        let s = db::create_session(&conn, Some(&p.id), None, None).unwrap();

        // 在建项目：会话出现在正常列表里
        assert!(db::list_sessions(&conn).unwrap().iter().any(|x| x.id == s.id));

        archive(&conn, &p.id).unwrap();
        assert!(
            !db::list_sessions(&conn).unwrap().iter().any(|x| x.id == s.id),
            "归档项目的会话不该出现在正常列表里"
        );
        assert_eq!(sessions(&conn, &p.id).unwrap().len(), 1, "记录本身还在");

        restore(&conn, &p.id).unwrap();
        assert!(db::list_sessions(&conn).unwrap().iter().any(|x| x.id == s.id));
    }

    #[test]
    fn an_archived_project_is_read_only() {
        let tmp = TempDb::new("readonly");
        let conn = db::open(tmp.path()).unwrap();
        let dir = real_dir("readonly");
        let p = create(&conn, "项目", &dir.to_string_lossy()).unwrap();
        archive(&conn, &p.id).unwrap();

        assert!(rename(&conn, &p.id, "改个名").is_err());
        assert!(set_path(&conn, &p.id, &dir.to_string_lossy()).is_err());
        assert!(delete(&conn, &p.id).is_err(), "归档里没有彻底删除");
    }

    #[test]
    fn deleting_a_project_takes_its_sessions_and_messages_but_not_others() {
        let tmp = TempDb::new("delete");
        let conn = db::open(tmp.path()).unwrap();
        let dir = real_dir("delete");
        let p = create(&conn, "要删的", &dir.to_string_lossy()).unwrap();
        let keep = create(&conn, "留着的", &dir.to_string_lossy()).unwrap();
        let a = db::create_session(&conn, Some(&p.id), None, None).unwrap();
        let b = db::create_session(&conn, Some(&keep.id), None, None).unwrap();
        db::append_message(&conn, &a.id, "user", "你好", None, None, None).unwrap();

        delete(&conn, &p.id).unwrap();
        assert!(db::get_session(&conn, &a.id).unwrap().is_none());
        assert!(db::list_messages(&conn, &a.id).unwrap().is_empty());
        assert!(!list(&conn, false).unwrap().iter().any(|x| x.id == p.id));
        assert!(list(&conn, true).unwrap().is_empty(), "删掉的项目不进归档");
        assert!(db::get_session(&conn, &b.id).unwrap().is_some(), "别的项目不受影响");
    }

    #[test]
    fn a_project_session_resolves_to_the_project_directory() {
        let tmp = TempDb::new("dir");
        let conn = db::open(tmp.path()).unwrap();
        let dir = real_dir("dir");
        let p = create(&conn, "项目", &dir.to_string_lossy()).unwrap();
        let s = db::create_session(&conn, Some(&p.id), None, None).unwrap();
        let loose = db::create_session(&conn, None, None, None).unwrap();

        assert_eq!(
            dir_for_session(&conn, &s.id).unwrap().as_deref(),
            Some(p.path.as_str())
        );
        assert_eq!(dir_for_session(&conn, &loose.id).unwrap(), None);
    }

    #[test]
    fn an_archived_session_never_falls_back_to_the_global_workspace() {
        let tmp = TempDb::new("archived-dir");
        let conn = db::open(tmp.path()).unwrap();
        let dir = real_dir("archived-dir");
        let p = create(&conn, "项目", &dir.to_string_lossy()).unwrap();
        let s = db::create_session(&conn, Some(&p.id), None, None).unwrap();
        archive(&conn, &p.id).unwrap();

        assert!(
            dir_for_session(&conn, &s.id).is_err(),
            "归档会话不能拿到任何工作目录，尤其不能回落到全局目录"
        );
    }
}
