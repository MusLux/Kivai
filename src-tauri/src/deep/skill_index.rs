//! 提示词里「可用技能」索引的参数。
//!
//! 只有一个用户旋钮：**最多列多少条技能**（全局，存在 `meta` 表）。
//!
//! 描述长度不单独做开关：索引里每条截多长是
//! [`crate::deep::skills::INDEX_DESCRIPTION_CHARS`] 常量（2026-12-25 用户定 50 字；
//! 描述本身允许写到 `MAX_DESCRIPTION_CHARS` = 200 字）——这个常数影响所有技能的
//! 索引写法，不适合让用户随手拨。
//!
//! 条数上限存在 `meta` 表，和深度设置同一套。它只影响**提示词里那份清单**：
//! `kivai_skill` 的 `list` / `search` 仍然看得到全部技能，模型真要用哪个用名字
//! 去读。所以调小上限不会让技能消失，只是不再每轮把整张清单摆出来。
//!
//! 项目自带的 `.agents/skills` 要不要跳过不由用户决定：项目里的 `AGENTS.md`
//! 自己讲了技能（或指向一份讲技能的文件）时，索引才不重复列——判断和记录都在
//! [`crate::project_memory`]。`.kivai/skills` 和全局技能始终照旧。

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::db;
use crate::error::Result;

/// 默认列 40 条：索引本身每轮都要付 token，40 条已经覆盖常用技能；
/// 超过这个数，让模型用 `kivai_skill` 的 `search` 按需找更划算。
///
/// 2026-12-02 从 100 收到 40。描述长度另见
/// [`crate::deep::skills::INDEX_DESCRIPTION_CHARS`]（2026-12-25 改为 50）。
pub const DEFAULT_MAX_ENTRIES: usize = 40;
/// 下限 10 条：再少就等于让模型几乎看不见技能（想彻底关掉应该走别的路）。
pub const MIN_MAX_ENTRIES: usize = 10;
/// 上限 500 条：再多也不会有人手工维护得过来。
pub const MAX_MAX_ENTRIES: usize = 500;

const MAX_ENTRIES_KEY: &str = "skill_index_max_entries";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexSettings {
    /// 提示词索引最多列多少条技能。
    pub max_entries: usize,
}

impl Default for IndexSettings {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

pub fn settings(conn: &Connection) -> IndexSettings {
    let max_entries = db::get_meta(conn, MAX_ENTRIES_KEY)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_ENTRIES)
        .clamp(MIN_MAX_ENTRIES, MAX_MAX_ENTRIES);
    IndexSettings { max_entries }
}

pub fn set_settings(conn: &Connection, next: IndexSettings) -> Result<IndexSettings> {
    let max_entries = next
        .max_entries
        .clamp(MIN_MAX_ENTRIES, MAX_MAX_ENTRIES);
    db::set_meta(conn, MAX_ENTRIES_KEY, &max_entries.to_string())?;
    Ok(settings(conn))
}

/// 取生效值。调用方每轮现读，改了设置下一轮就生效。
pub fn max_entries(conn: &Connection) -> usize {
    settings(conn).max_entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDb {
        dir: PathBuf,
        db: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-skillidx-{tag}-{}",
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
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn defaults_and_roundtrip() {
        let t = TempDb::new("roundtrip");
        let conn = t.conn();
        assert_eq!(max_entries(&conn), DEFAULT_MAX_ENTRIES);
        assert_eq!(
            set_settings(&conn, IndexSettings { max_entries: 30 })
                .unwrap()
                .max_entries,
            30
        );
        assert_eq!(max_entries(&conn), 30);
    }

    #[test]
    fn out_of_range_is_clamped() {
        let t = TempDb::new("clamp");
        let conn = t.conn();
        assert_eq!(
            set_settings(&conn, IndexSettings { max_entries: 1 })
                .unwrap()
                .max_entries,
            MIN_MAX_ENTRIES
        );
        assert_eq!(
            set_settings(&conn, IndexSettings { max_entries: 99999 })
                .unwrap()
                .max_entries,
            MAX_MAX_ENTRIES
        );
    }
}
