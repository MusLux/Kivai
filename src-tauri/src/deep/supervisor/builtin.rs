//! 随包内置的默认子 Agent 定义。
//!
//! 定义随安装包分发（`builtin/subagents.json`，编译进二进制，和
//! `provider_catalog` 同一套），启动时由 [`sync`] 播种进用户库：
//!
//! - 缺的插入（`built_in = 1`），并连到当前所有**在建**项目；
//! - 已存在的按清单刷新内容字段，**保留用户改过的 `enabled`**；项目关联不动
//!   （用户在某项目取消勾选后，重启不会自动加回来）；
//! - 清单里的名字已被用户自建定义占用时跳过这一条，不覆盖、不改名用户的行。
//!
//! 之后新建的项目由 `project::create` 调 [`link_new_project`] 连上所有内置行。
//!
//! 内置行只是「界面只读 + 不能删」，运行时权限、工具交集、并发判据全部和普通
//! 定义走同一条路——`built_in` 不参与那些判断（和扩展系统的 `built_in` 同一条规矩）。

use super::defs;
use crate::db;
use crate::error::{KivaiError, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::OnceLock;

const BUNDLED: &[u8] = include_bytes!("../../../builtin/subagents.json");

/// 一条随包内置定义。字段和 `Subagent` 比少了 id/时间戳/模型/启停：
/// 内置一律继承调用方模型、播种时启用，由用户之后自行停用。
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuiltinSubagent {
    pub id: String,
    pub name: String,
    pub purpose: String,
    #[serde(default)]
    pub tools: Vec<String>,
    pub mode_ceiling: String,
    #[serde(default)]
    pub background_ok: bool,
    #[serde(default = "default_true")]
    pub read_project_docs: bool,
}

fn default_true() -> bool {
    true
}

static CACHE: OnceLock<std::result::Result<Vec<BuiltinSubagent>, String>> = OnceLock::new();

/// 整份随包清单（按文件顺序）。解析/校验失败说明打进去的数据坏了。
pub fn list() -> Result<Vec<BuiltinSubagent>> {
    match CACHE.get_or_init(|| parse(BUNDLED)) {
        Ok(list) => Ok(list.clone()),
        Err(e) => Err(KivaiError::Msg(format!("内置子 Agent 清单不可用：{e}"))),
    }
}

/// 解析并校验清单。校验复用 `defs` 的同一套规则（名字、用途、工具、天花板），
/// 另加两条只对内置成立的要求：id 带 `builtin-` 前缀、id/名字都唯一。
fn parse(bytes: &[u8]) -> std::result::Result<Vec<BuiltinSubagent>, String> {
    let raw: Vec<BuiltinSubagent> =
        serde_json::from_slice(bytes).map_err(|e| format!("解析失败：{e}"))?;
    if raw.is_empty() {
        return Err("清单是空的".into());
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for e in raw {
        let id = e.id.trim();
        if id.is_empty() || !id.starts_with("builtin-") || id.chars().any(|c| c.is_control()) {
            return Err(format!("id「{}」不合规：必须带 builtin- 前缀且非空", e.id));
        }
        if !ids.insert(id.to_string()) {
            return Err(format!("id「{id}」重复"));
        }
        let name = defs::clean_name(&e.name).map_err(|x| x.to_string())?;
        if !names.insert(name.clone()) {
            return Err(format!("名字「{name}」重复"));
        }
        let purpose = defs::clean_purpose(&e.purpose).map_err(|x| x.to_string())?;
        let tools = defs::clean_tools(&e.tools).map_err(|x| x.to_string())?;
        let mode_ceiling = defs::clean_mode(&e.mode_ceiling).map_err(|x| x.to_string())?;
        out.push(BuiltinSubagent {
            id: id.to_string(),
            name,
            purpose,
            tools,
            mode_ceiling,
            background_ok: e.background_ok,
            read_project_docs: e.read_project_docs,
        });
    }
    Ok(out)
}

/// 启动时同步随包清单进库。每次启动都跑，幂等。
pub fn sync(conn: &Connection) -> Result<()> {
    sync_with(conn, &list()?)
}

/// 可注入清单的同步实现（测试用来模拟「升级带新条目」）。
fn sync_with(conn: &Connection, defs: &[BuiltinSubagent]) -> Result<()> {
    for def in defs {
        sync_one(conn, def)?;
    }
    Ok(())
}

fn sync_one(conn: &Connection, def: &BuiltinSubagent) -> Result<()> {
    let now = db::now_ms();
    let tools_json = serde_json::to_string(&def.tools)?;
    let existing: Option<bool> = conn
        .query_row(
            "SELECT built_in FROM subagents WHERE id = ?1",
            params![def.id],
            |r| Ok(r.get::<_, i64>(0)? != 0),
        )
        .optional()?;

    match existing {
        Some(true) => {
            // 内置内容以随包清单为准；enabled / 项目关联 是用户的状态，不动。
            conn.execute(
                "UPDATE subagents SET
                   name = ?2, purpose = ?3, endpoint_id = NULL, model = NULL,
                   tools_json = ?4, mode_ceiling = ?5, background_ok = ?6,
                   read_project_docs = ?7, updated_at = ?8
                 WHERE id = ?1 AND built_in = 1",
                params![
                    def.id,
                    def.name,
                    def.purpose,
                    tools_json,
                    def.mode_ceiling,
                    def.background_ok as i64,
                    def.read_project_docs as i64,
                    now,
                ],
            )?;
        }
        Some(false) => {
            // 固定 id 撞上了用户自建行（理论上不该发生）：不碰用户的行。
            eprintln!(
                "[子 Agent] 内置定义 id「{}」已被非内置行占用，跳过。",
                def.id
            );
        }
        None => {
            let name_taken: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM subagents WHERE name = ?1)",
                params![def.name],
                |r| r.get(0),
            )?;
            if name_taken {
                eprintln!(
                    "[子 Agent] 内置定义「{}」与已有定义重名，跳过播种。",
                    def.name
                );
                return Ok(());
            }
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO subagents
                   (id, name, purpose, endpoint_id, model, tools_json,
                    mode_ceiling, background_ok, read_project_docs, enabled, built_in,
                    created_at, updated_at)
                 VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, ?6, ?7, 1, 1, ?8, ?8)",
                params![
                    def.id,
                    def.name,
                    def.purpose,
                    tools_json,
                    def.mode_ceiling,
                    def.background_ok as i64,
                    def.read_project_docs as i64,
                    now,
                ],
            )?;
            // 默认应用到当前所有在建项目。归档项目不连。
            tx.execute(
                "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
                 SELECT ?1, id, ?2 FROM projects WHERE archived_at IS NULL",
                params![def.id, now],
            )?;
            tx.commit()?;
        }
    }
    Ok(())
}

/// 新项目创建时连上所有内置行（启用与否都连，运行时仍按 `enabled` 过滤）。
pub fn link_new_project(conn: &Connection, project_id: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
         SELECT id, ?1, ?2 FROM subagents WHERE built_in = 1",
        params![project_id, db::now_ms()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SubagentDraft;
    use std::path::{Path, PathBuf};

    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-builtin-subagent-test-{tag}-{}.sqlite",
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

    fn project(conn: &Connection, tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "kivai-builtin-subagent-dir-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::deep::project::create(conn, tag, &dir.to_string_lossy())
            .unwrap()
            .id
    }

    #[test]
    fn shipped_manifest_is_valid_and_has_the_four_defaults() {
        let all = list().unwrap();
        assert_eq!(all.len(), 4);
        let names: HashSet<&str> = all.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names.len(), 4);
        for d in &all {
            assert!(d.id.starts_with("builtin-"));
            assert_eq!(d.mode_ceiling, "read_only");
            for t in &d.tools {
                assert!(
                    !defs::BLOCKED_TOOLS.contains(&t.as_str()),
                    "{} 不能带禁止工具 {t}",
                    d.id
                );
            }
        }
        assert!(names.contains("探索"));
        assert!(names.contains("网页调研"));
        assert!(names.contains("审查"));
        assert!(names.contains("方案规划"));
    }

    #[test]
    fn sync_seeds_builtins_and_links_only_active_projects() {
        let tmp = TempDb::new("seed");
        let conn = db::open(tmp.path()).unwrap();
        let active = project(&conn, "active");
        let archived = project(&conn, "archived");
        crate::deep::project::archive(&conn, &archived).unwrap();

        sync(&conn).unwrap();
        let all = defs::list(&conn).unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.iter().all(|d| d.built_in && d.enabled));
        assert_eq!(defs::list_for_project(&conn, &active).unwrap().len(), 4);
        assert!(defs::list_for_project(&conn, &archived).unwrap().is_empty());
    }

    #[test]
    fn sync_is_idempotent_and_preserves_enabled_and_unlinks() {
        let tmp = TempDb::new("idem");
        let conn = db::open(tmp.path()).unwrap();
        let p = project(&conn, "p");
        sync(&conn).unwrap();

        let explore = defs::get(&conn, "builtin-explore").unwrap().unwrap();
        defs::set_enabled(&conn, &explore.id, false).unwrap();
        defs::set_project_subagents(&conn, &p, &[]).unwrap();

        sync(&conn).unwrap();
        assert_eq!(defs::list(&conn).unwrap().len(), 4);
        let after = defs::get(&conn, "builtin-explore").unwrap().unwrap();
        assert!(!after.enabled, "用户停用的状态不能被同步覆盖");
        assert!(
            defs::list_for_project(&conn, &p).unwrap().is_empty(),
            "用户取消的项目关联不能被同步加回来"
        );
    }

    #[test]
    fn name_collision_with_user_definition_skips_that_entry() {
        let tmp = TempDb::new("collision");
        let conn = db::open(tmp.path()).unwrap();
        let user = defs::create(
            &conn,
            SubagentDraft {
                name: "探索".into(),
                purpose: "我自己建的探索".into(),
                project_ids: Vec::new(),
                endpoint_id: None,
                model: None,
                tools: vec!["kivai_read_file".into()],
                mode_ceiling: "read_only".into(),
                background_ok: false,
                read_project_docs: true,
                enabled: true,
            },
        )
        .unwrap();

        sync(&conn).unwrap();
        assert!(defs::get(&conn, "builtin-explore").unwrap().is_none());
        assert_eq!(defs::list(&conn).unwrap().len(), 4, "3 个内置 + 1 个用户定义");
        let kept = defs::get(&conn, &user.id).unwrap().unwrap();
        assert_eq!(kept.name, "探索");
        assert!(!kept.built_in);
        assert_eq!(kept.purpose, "我自己建的探索");
    }

    #[test]
    fn new_projects_get_all_builtins_and_upgrades_link_existing_projects() {
        let tmp = TempDb::new("upgrade");
        let conn = db::open(tmp.path()).unwrap();
        let existing = project(&conn, "existing");
        let all = list().unwrap();
        // 模拟旧版本只有前两个内置
        sync_with(&conn, &all[..2]).unwrap();
        assert_eq!(defs::list_for_project(&conn, &existing).unwrap().len(), 2);

        // 升级：清单多了两条 → 补种并连到既有在建项目
        sync_with(&conn, &all).unwrap();
        assert_eq!(defs::list_for_project(&conn, &existing).unwrap().len(), 4);

        // 之后新建的项目自动带上全部内置
        let fresh = project(&conn, "fresh");
        assert_eq!(defs::list_for_project(&conn, &fresh).unwrap().len(), 4);
    }
}
