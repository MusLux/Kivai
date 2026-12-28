//! 发布方维护的内置模块清单（`builtin-modules.json`）。
//!
//! 这个文件只由出包流程铺到 exe 旁边，界面里没有编辑入口：改它等于改发布
//! 内容，必须重新出包。它决定「开元工具 / 开元插件」下有哪些只读模块、
//! 各叫什么名字，以及每个内置包落在哪些模块里。
//!
//! 只有内置包有固定模块归属，完全以本文件为准（清单没有 `modules` 字段）；
//! 用户包不使用本文件，也不自动归组：首次出现直接挂在自建分类下，分组由用户
//! 自己在面板里建模块、拖进去。
//!
//! 文件缺失或写坏时清空内置包归属（直接挂在开元分类下），不会因为缺文件而
//! 加载失败。写坏了也不会半截生效：解析是整份校验。

use super::manifest::{self, ExtensionKind};
use super::store;
use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// 安装目录里的文件名（仓库里叫 `builtin/modules.json`）。
pub const FILE_NAME: &str = "builtin-modules.json";
const SCHEMA: u32 = 1;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    schema: u32,
    /// 必须显式写出，哪怕空数组：漏写一节不应该悄悄把那一类模块全删了。
    tools: Vec<RawModule>,
    plugins: Vec<RawModule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModule {
    /// 稳定身份。改名只改 `name`；换 `id` 等于新建一个模块。
    id: String,
    name: String,
    #[serde(default)]
    packages: Vec<String>,
}

/// 一条通过校验的模块声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleSpec {
    pub id: String,
    pub name: String,
    pub packages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinModulesConfig {
    tools: Vec<ModuleSpec>,
    plugins: Vec<ModuleSpec>,
}

/// 安装目录里的配置。缺失、超限或解析失败都返回 `None`（调用方走旧行为）。
pub fn load(install_dir: Option<&Path>) -> Option<BuiltinModulesConfig> {
    let path = install_dir?.join(FILE_NAME);
    let size = std::fs::metadata(&path).ok()?.len();
    if size > MAX_CONFIG_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    parse(&bytes).ok()
}

/// 解析并校验整份配置。错误是给人看的说明（只在测试/诊断里用到）。
pub fn parse(bytes: &[u8]) -> std::result::Result<BuiltinModulesConfig, String> {
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!("内置模块配置超过 {MAX_CONFIG_BYTES} 字节。"));
    }
    // Windows 记事本可能存成带 BOM 的 UTF-8；JSON 本身不认 BOM，这里吞掉。
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let raw: RawConfig = serde_json::from_slice(bytes)
        .map_err(|e| format!("内置模块配置不是合法 JSON，或字段名/类型不对：{e}"))?;
    if raw.schema != SCHEMA {
        return Err(format!("内置模块配置 schema 必须是 {SCHEMA}。"));
    }
    Ok(BuiltinModulesConfig {
        tools: validate_modules("tools", raw.tools)?,
        plugins: validate_modules("plugins", raw.plugins)?,
    })
}

fn validate_modules(
    section: &str,
    raw: Vec<RawModule>,
) -> std::result::Result<Vec<ModuleSpec>, String> {
    if raw.len() > store::MAX_MODULES_PER_KIND {
        return Err(format!(
            "{section} 里最多 {} 个模块。",
            store::MAX_MODULES_PER_KIND
        ));
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (index, module) in raw.into_iter().enumerate() {
        let at = format!("{section}[{index}]");
        let id = module.id.trim();
        if !manifest::valid_ext_id(id) {
            return Err(format!(
                "{at}.id「{id}」不合法：小写字母开头，只能用小写字母/数字/下划线，2–32 个字符。"
            ));
        }
        if !ids.insert(id.to_string()) {
            return Err(format!("{at}.id「{id}」重复了；同一种类里 id 必须唯一。"));
        }
        let name = module.name.trim();
        if name.is_empty() || name.chars().count() > store::MAX_MODULE_CHARS {
            return Err(format!(
                "{at}.name 必须为 1–{} 个字符。",
                store::MAX_MODULE_CHARS
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(format!("{at}.name 不能包含控制字符。"));
        }
        if !names.insert(name.to_string()) {
            return Err(format!("{at}.name「{name}」重复了；同一种类里名字必须唯一。"));
        }
        let mut seen = HashSet::new();
        let mut packages = Vec::with_capacity(module.packages.len());
        for package in module.packages {
            let package = package.trim();
            if !manifest::valid_ext_id(package) {
                return Err(format!("{at}.packages 里的「{package}」不是合法扩展 id。"));
            }
            if !seen.insert(package.to_string()) {
                return Err(format!("{at}.packages 里的「{package}」重复了。"));
            }
            packages.push(package.to_string());
        }
        out.push(ModuleSpec {
            id: id.to_string(),
            name: name.to_string(),
            packages,
        });
    }
    Ok(out)
}

/// 配置里的模块 id 在库里的实际模块 id。
///
/// MCP 沿用历史固定 id（老库和标题栏引用都按它存）。以后新增的模块用
/// `builtin-{kind}-{id}` 派生：只依赖发布方 id，不受显示名影响。
pub fn db_module_id(kind: ExtensionKind, id: &str) -> String {
    match (kind, id) {
        (ExtensionKind::Tool, "mcp") => store::BUILTIN_TOOL_MODULE_ID.to_string(),
        (ExtensionKind::Plugin, "mcp") => store::BUILTIN_PLUGIN_MODULE_ID.to_string(),
        _ => format!("builtin-{}-{id}", kind.as_str()),
    }
}

/// 配置生效后，每个内置包该落在哪些模块里。
#[derive(Debug, Default)]
pub struct Placements {
    tools: HashMap<String, Vec<String>>,
    plugins: HashMap<String, Vec<String>>,
}

impl Placements {
    pub fn modules_for(&self, kind: ExtensionKind, package_id: &str) -> &[String] {
        let map = match kind {
            ExtensionKind::Tool => &self.tools,
            ExtensionKind::Plugin => &self.plugins,
        };
        map.get(package_id).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// 按配置同步库里的内置模块，并算出包归属。
///
/// 顺序是先删配置里没有的内置模块、再建/改名，改名的目标名字才不会被旧模块
/// 占着。返回的归属只包含「库里真实存在」的模块：配置写了但同步被跳过的条目
/// 不会硬塞进成员表。
pub fn sync(conn: &Connection, config: &BuiltinModulesConfig) -> Result<Placements> {
    let tx = conn.unchecked_transaction()?;
    let tools = sync_kind(&tx, ExtensionKind::Tool, &config.tools)?;
    let plugins = sync_kind(&tx, ExtensionKind::Plugin, &config.plugins)?;
    tx.commit()?;
    Ok(Placements { tools, plugins })
}

/// 老库兼容：早期的内置工具模块是按名字建的行，叫「CLI」，id 不一定是
/// `builtin-tool-cli`。改名之后同步会认不出它并删掉，连带丢成员和标题栏引用，
/// 所以先把它认成「基础」，再让第二轮的按名认领接住。
///
/// 返回 `true` 表示这次真的改了一行。已经有「基础」这个名字时**不强行改**
/// （会撞 `(kind, name)` 唯一索引），交给现有同步规则处理；这是极小概率的边角。
fn claim_legacy_cli_module(conn: &Connection) -> Result<bool> {
    let target = db_module_id(ExtensionKind::Tool, "cli");
    if store::module_get(conn, &target)?.is_some() {
        return Ok(false);
    }
    let legacy: Option<String> = conn
        .query_row(
            "SELECT id FROM extension_modules
              WHERE kind = 'tool' AND built_in = 1 AND name = 'CLI'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(id) = legacy else {
        return Ok(false);
    };
    let taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM extension_modules WHERE kind = 'tool' AND name = '基础')",
        [],
        |row| row.get::<_, i64>(0),
    )? != 0;
    if taken {
        return Ok(false);
    }
    conn.execute(
        "UPDATE extension_modules SET name = '基础' WHERE id = ?1",
        params![id],
    )?;
    Ok(true)
}

fn sync_kind(
    conn: &Connection,
    kind: ExtensionKind,
    specs: &[ModuleSpec],
) -> Result<HashMap<String, Vec<String>>> {
    // 老库里的「CLI」先认出来；同时记下这次启动是不是正好要把
    // `builtin-tool-cli` 从「CLI」改成「基础」——标题栏快照只在那一次迁。
    let (legacy_moved, was_cli) = if kind == ExtensionKind::Tool {
        let moved = claim_legacy_cli_module(conn)?;
        let named_cli = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM extension_modules WHERE id = ?1 AND name = 'CLI')",
            params![db_module_id(kind, "cli")],
            |row| row.get::<_, i64>(0),
        )? != 0;
        (moved, named_cli)
    } else {
        (false, false)
    };

    let wanted: Vec<(String, String)> = specs
        .iter()
        .map(|spec| (db_module_id(kind, &spec.id), spec.name.clone()))
        .collect();
    let actual = store::sync_builtin_modules_in(conn, kind.as_str(), &wanted)?;

    // 内置模块的顺序**每次同步都重写**，不只是首次建库：发布清单改了顺序，
    // 老库下次启动就得跟着变。用户模块的 `sort_order` 恒为 0，不受影响。
    let ordered: Vec<String> = specs
        .iter()
        .filter_map(|spec| actual.get(&db_module_id(kind, &spec.id)).cloned())
        .collect();
    store::set_builtin_module_order_in(conn, kind.as_str(), &ordered)?;

    // 标题栏里的模块节点是快照（面板改名不回溯），但「CLI → 基础」是发布方
    // 自己改名，只在升级那一次顺手把精确匹配的旧名迁掉；用户后来改过的
    // 快照名不会被这次迁移碰。
    if kind == ExtensionKind::Tool
        && (legacy_moved || was_cli)
        && let Some(module_id) = actual.get(&db_module_id(kind, "cli"))
    {
        store::rename_titlebar_labels_in(conn, module_id, "CLI", "基础")?;
    }

    let mut placements: HashMap<String, Vec<String>> = HashMap::new();
    for spec in specs {
        let Some(module_id) = actual.get(&db_module_id(kind, &spec.id)) else {
            continue;
        };
        for package in &spec.packages {
            let ids = placements.entry(package.clone()).or_default();
            if !ids.contains(module_id) {
                ids.push(module_id.clone());
            }
        }
    }
    Ok(placements)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(crate::db::SCHEMA).expect("schema");
        conn
    }

    fn shipped() -> BuiltinModulesConfig {
        parse(include_bytes!("../../../builtin/modules.json")).expect("随包清单")
    }

    /// 内置包目录里真实存在的扩展包 id。
    ///
    /// 发布方改 `builtin/modules.json` 的 id/名字/分组时，测试不跟着改：
    /// 这里只校验清单引用的包确实存在、包目录名和清单 id 一致——那种才是
    /// 真错误（清单写错包名，加载后包会没有归属）。
    fn builtin_packages_on_disk(kind: ExtensionKind) -> Vec<String> {
        let category = match kind {
            ExtensionKind::Tool => "ExtensionTool",
            ExtensionKind::Plugin => "ExtensionPlugin",
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("builtin")
            .join(category);
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("内置包目录") {
            let entry = entry.expect("目录项");
            if !entry.path().is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            let bytes = std::fs::read(entry.path().join("extension.json"))
                .unwrap_or_else(|_| panic!("内置包「{id}」缺少 extension.json"));
            let value: serde_json::Value = serde_json::from_slice(&bytes)
                .unwrap_or_else(|e| panic!("内置包「{id}」的 extension.json 不是合法 JSON：{e}"));
            assert_eq!(
                value["id"].as_str(),
                Some(id.as_str()),
                "内置包目录名和清单 id 不一致"
            );
            out.push(id);
        }
        out
    }

    /// 清单里的 id/名字/分组顺序都是发布方的自由；测试只钉两个不变式：
    /// 引用的包必须真实存在（防止改名后清单漏改），以及同一类里 id/名字唯一
    /// （`parse` 已经校验，这里用随包清单走一遍）。
    #[test]
    fn shipped_config_only_names_real_builtin_packages() {
        let config = shipped();
        for (kind, specs) in [
            (ExtensionKind::Tool, &config.tools),
            (ExtensionKind::Plugin, &config.plugins),
        ] {
            let on_disk = builtin_packages_on_disk(kind);
            for spec in specs {
                for package in &spec.packages {
                    assert!(
                        on_disk.iter().any(|id| id == package),
                        "内置{}模块「{}」（id {}）引用了不存在的内置包「{}」；现有包：{:?}",
                        if kind == ExtensionKind::Tool { "工具" } else { "插件" },
                        spec.name,
                        spec.id,
                        package,
                        on_disk
                    );
                }
            }
        }
    }

    /// `mcp` 和派生 id 的映射是代码规则，和清单里有没有 `mcp` 无关。
    /// 发布方换掉 `mcp` 的 id 时，那条老模块会被当成普通模块删旧建新，
    /// 所以这里只钉函数行为，不钉随包清单的内容。
    #[test]
    fn mcp_and_derived_ids_follow_the_fixed_mapping() {
        assert_eq!(
            db_module_id(ExtensionKind::Tool, "mcp"),
            store::BUILTIN_TOOL_MODULE_ID
        );
        assert_eq!(
            db_module_id(ExtensionKind::Plugin, "mcp"),
            store::BUILTIN_PLUGIN_MODULE_ID
        );
        assert_eq!(
            db_module_id(ExtensionKind::Tool, "translate"),
            "builtin-tool-translate"
        );
        assert_eq!(
            db_module_id(ExtensionKind::Plugin, "draw"),
            "builtin-plugin-draw"
        );
    }

    #[test]
    fn empty_lists_are_valid_but_missing_sections_are_not() {
        assert!(parse(br#"{"schema":1,"tools":[],"plugins":[]}"#).is_ok());
        // 记事本存出来的 UTF-8 BOM 不该让整份配置被当成坏的。
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(br#"{"schema":1,"tools":[],"plugins":[]}"#);
        assert!(parse(&with_bom).is_ok());
        for bad in [
            // 漏写一节会悄悄删掉那一类模块，所以按错误处理。
            br#"{"schema":1,"tools":[]}"#.as_slice(),
            br#"{"schema":2,"tools":[],"plugins":[]}"#.as_slice(),
            br#"{"schema":1,"tools":[],"plugins":[],"extra":1}"#.as_slice(),
        ] {
            assert!(parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn ids_names_and_packages_are_validated() {
        let bad = [
            r#"{"schema":1,"tools":[{"id":"MCP","name":"MCP"}],"plugins":[]}"#,
            r#"{"schema":1,"tools":[{"id":"m","name":"MCP"}],"plugins":[]}"#,
            r#"{"schema":1,"tools":[{"id":"mcp","name":""}],"plugins":[]}"#,
            r#"{"schema":1,"tools":[{"id":"mcp","name":"MCP"},{"id":"mcp","name":"别的"}],"plugins":[]}"#,
            r#"{"schema":1,"tools":[{"id":"mcp","name":"MCP"},{"id":"draw","name":"MCP"}],"plugins":[]}"#,
            r#"{"schema":1,"tools":[{"id":"mcp","name":"MCP","packages":["Bad"]}],"plugins":[]}"#,
            r#"{"schema":1,"tools":[{"id":"mcp","name":"MCP","packages":["draw","draw"]}],"plugins":[]}"#,
        ];
        for config in bad {
            assert!(parse(config.as_bytes()).is_err(), "{config}");
        }

        // 工具和插件是两套命名空间：同名同 id 可以并存。
        assert!(parse(
            br#"{"schema":1,
                "tools":[{"id":"mcp","name":"MCP"}],
                "plugins":[{"id":"mcp","name":"MCP"}]}"#
        )
        .is_ok());
    }

    /// 内置模块的顺序**每次同步都按清单重写**：老库、新库、改过顺序的库
    /// 都以清单为准；用户模块的顺序不受影响。
    ///
    /// 期望值直接从随包清单里取，所以发布方调整模块顺序或改名时这里不用改。
    #[test]
    fn every_sync_rewrites_builtin_order_from_the_manifest() {
        let c = conn();
        let user = store::module_add(&c, "tool", "我的工具").expect("user module");
        c.execute(
            "UPDATE extension_modules SET sort_order = 9 WHERE id = ?1",
            params![user.id],
        )
        .expect("用户模块先占一个顺序");

        let config = shipped();
        let expected: Vec<String> = config.tools.iter().map(|m| m.name.clone()).collect();

        sync(&c, &config).expect("sync");
        assert_eq!(builtin_tool_names(&c), expected);

        let user_order: i64 = c
            .query_row(
                "SELECT sort_order FROM extension_modules WHERE id = ?1",
                params![user.id],
                |row| row.get(0),
            )
            .expect("user row");
        assert_eq!(user_order, 9, "用户模块的顺序不该被清单重写");

        // 再同步一次（模拟下次启动）结果一样，不会越写越乱。
        sync(&c, &config).expect("sync again");
        assert_eq!(builtin_tool_names(&c), expected);
    }

    fn builtin_tool_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM extension_modules
                  WHERE kind = 'tool' AND built_in = 1 ORDER BY sort_order, rowid",
            )
            .expect("stmt");
        stmt.query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect")
    }

    /// 老库：按名字建的「CLI」被认成「基础」，成员和标题栏引用都不断。
    #[test]
    fn a_legacy_cli_module_is_claimed_and_its_titlebar_snapshot_is_renamed() {
        let c = conn();
        c.execute(
            "INSERT INTO extension_modules (id, kind, name, built_in, created_at)
             VALUES ('legacy-cli', 'tool', 'CLI', 1, 1)",
            [],
        )
        .expect("legacy module");
        let snapshot =
            store::titlebar_add(&c, None, "module", "legacy-cli", "CLI").expect("snapshot");
        let group = store::titlebar_add(&c, None, "component", "g", "分组").expect("component");
        let other = store::titlebar_add(
            &c,
            Some(&group.id),
            "module",
            store::BUILTIN_TOOL_MODULE_ID,
            "CLI",
        )
        .expect("别的模块的快照");

        // 这条测的是老库迁移本身，用一份自带的清单：发布方以后把 `cli`
        // 从随包清单里改掉，也不影响这里。
        let config = BuiltinModulesConfig {
            tools: vec![ModuleSpec {
                id: "cli".into(),
                name: "基础".into(),
                packages: vec!["kivai_terminal".into()],
            }],
            plugins: Vec::new(),
        };
        let placements = sync(&c, &config).expect("sync");

        let (id, name): (String, String) = c
            .query_row(
                "SELECT id, name FROM extension_modules WHERE kind = 'tool' AND name = '基础'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("基础");
        assert_eq!(id, "legacy-cli", "老 id 要保住，成员和引用才不会断");
        assert_eq!(
            placements.modules_for(ExtensionKind::Tool, "kivai_terminal"),
            &["legacy-cli".to_string()],
            "终端包仍然落在原来那一行里"
        );
        // 索引里没有第二行「基础」，也不会多出一个 builtin-tool-cli。
        let extra: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM extension_modules WHERE id = 'builtin-tool-cli'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(extra, 0);

        let label = |id: &str| -> String {
            c.query_row(
                "SELECT label FROM extension_titlebar WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("node")
        };
        assert_eq!(label(&snapshot.id), "基础");
        assert_eq!(label(&other.id), "CLI", "别的模块的旧快照不该跟着改");
        assert_eq!(name, "基础");
    }
}
