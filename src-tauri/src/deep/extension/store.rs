//! 扩展在数据库里的三件小事：插件开关、模块关联、UI 小存储。
//!
//! 扩展开关的**真值在库里**：清单的 `default_enabled` 只在没有行时兜底。
//! 这样用户关掉一个开元插件之后，升级/重扫清单不会把它又打开。

use crate::db;
use crate::error::{Result, fail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

/// `window.kivai.storage` 每个扩展的总上限。
pub const STORAGE_BYTES: usize = 64 * 1024;
/// 单个 key 的长度上限（避免用户把整份文档塞进 key）。
pub const MAX_KEY_CHARS: usize = 128;

/// 标题栏节点总数上限。它只是引用，不是扩展包，但也不该被写成一棵巨树。
pub const MAX_TITLEBAR_NODES: usize = 128;
/// 标题栏节点显示名的长度上限。
pub const MAX_TITLEBAR_LABEL: usize = 60;
/// 模块名上限（面板新建/改名模块用）。
pub const MAX_MODULE_CHARS: usize = 40;
/// 工具模块、插件模块各最多多少个。
pub const MAX_MODULES_PER_KIND: usize = 64;
/// 一个模块最多放多少个扩展。
pub const MAX_MODULE_MEMBERS: usize = 256;

/// 开元模块的固定 id。开元工具/插件只能待在开元模块里。
pub const BUILTIN_TOOL_MODULE_ID: &str = "builtin-mcp-tool";
pub const BUILTIN_PLUGIN_MODULE_ID: &str = "builtin-mcp-plugin";
/// 内置固定 MCP 模块在发布方清单缺失时的默认名。
pub const BUILTIN_TOOL_MODULE: &str = "MCP";
pub const BUILTIN_PLUGIN_MODULE: &str = "MCP";
/// 两套默认的「未分类」模块。扫描/关联进来、又没有模块归属的包落到这里。
/// 空着的时候管理器不画它，所以用户看到的仍然只有自己建的模块。
pub const DEFAULT_TOOL_MODULE_ID: &str = "default-custom-tool";
pub const DEFAULT_PLUGIN_MODULE_ID: &str = "default-custom-plugin";
pub const DEFAULT_TOOL_MODULE: &str = "未分类";
pub const DEFAULT_PLUGIN_MODULE: &str = "未分类";
/// 自建区里的锁定模块（2026-11-01）。用户装的本地 MCP 插件钉在这里，不能拖出。
pub const LOCKED_MCP_MODULE_NAME: &str = "MCP（自建）";

/// 最多关联多少个外部扩展包。只是防止一张表被写成无底洞。
pub const MAX_LINKED_PACKAGES: usize = 128;
/// 关联路径的长度上限（字符数）。Windows 的常规路径远短于这个数。
pub const MAX_LINKED_ROOT_CHARS: usize = 1024;

/// 一条关联记录：用户把扫描目录之外的一个包链进来。
///
/// 它**不是**扩展包本体：`root` 指向用户自己的目录，移除只删这一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedPackage {
    pub extension_id: String,
    /// `tool` / `plugin`。关联时按清单校验过；之后清单改了 kind 会按错误报。
    pub kind: String,
    pub root: String,
}

/// 一条标题栏节点。`kind` 只有 `component` / `module` / `tool`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitlebarNode {
    pub id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    pub ref_id: String,
    pub label: String,
    pub sort: i64,
}

impl TitlebarNode {
    pub fn is_module(&self) -> bool {
        self.kind == "module"
    }
    pub fn is_tool(&self) -> bool {
        self.kind == "tool"
    }
}

/// 标题栏节点的读写。
///
/// 根节点可以是 component、module 或 tool：模块/工具直接放上标题栏时就相当于
/// 一个组件，不再强制先建组件。component 只是可选的分组容器。树最多三层：
/// component → module → tool；tool 也可以挂在根或 component 下。别的形状在
/// 后端直接拒绝——前端画不出来，也不该让一条坏节点把整棵树带崩。
pub fn titlebar_list(conn: &Connection) -> Result<Vec<TitlebarNode>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_id, kind, ref_id, label, sort
           FROM extension_titlebar
          ORDER BY (parent_id IS NOT NULL), sort, rowid",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(TitlebarNode {
            id: row.get(0)?,
            parent_id: row.get(1)?,
            kind: row.get(2)?,
            ref_id: row.get(3)?,
            label: row.get(4)?,
            sort: row.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn titlebar_node(conn: &Connection, id: &str) -> Result<Option<TitlebarNode>> {
    Ok(conn
        .query_row(
            "SELECT id, parent_id, kind, ref_id, label, sort
               FROM extension_titlebar WHERE id = ?1",
            params![id],
            |row| {
                Ok(TitlebarNode {
                    id: row.get(0)?,
                    parent_id: row.get(1)?,
                    kind: row.get(2)?,
                    ref_id: row.get(3)?,
                    label: row.get(4)?,
                    sort: row.get(5)?,
                })
            },
        )
        .optional()?)
}

/// 加一个节点。调用方负责校验 `tool` 指向的扩展确实是工具。
///
/// `parent_id` 的规则：
/// - 根：component、module、tool 都可以；
/// - component：只能是根，不能挂到别的节点下；
/// - module：根或 component 下；
/// - tool：根、component 或 module 下。
pub fn titlebar_add(
    conn: &Connection,
    parent_id: Option<&str>,
    kind: &str,
    ref_id: &str,
    label: &str,
) -> Result<TitlebarNode> {
    let kind = kind.trim();
    if !matches!(kind, "component" | "module" | "tool") {
        return fail("标题栏节点类型只能是 component、module 或 tool。");
    }
    let label = valid_label(label)?;
    let ref_id = ref_id.trim();
    if ref_id.is_empty() {
        return fail("标题栏节点的引用不能为空。");
    }
    if kind == "module" && ref_id.chars().count() > MAX_MODULE_CHARS {
        return fail(format!("模块名最长 {MAX_MODULE_CHARS} 个字符。"));
    }

    let total: i64 = conn.query_row("SELECT COUNT(*) FROM extension_titlebar", [], |r| r.get(0))?;
    if total as usize >= MAX_TITLEBAR_NODES {
        return fail(format!("标题栏节点最多 {MAX_TITLEBAR_NODES} 个。"));
    }

    let parent = match parent_id {
        Some(pid) => {
            let node = titlebar_node(conn, pid)?
                .ok_or_else(|| crate::error::KivaiError::Msg("父节点不存在。".into()))?;
            match (kind, node.kind.as_str()) {
                ("component", _) => return fail("组件不能挂在别的节点下面。"),
                ("module", "component") => Some(node),
                ("tool", "component" | "module") => Some(node),
                ("module", _) => {
                    return fail("模块只能放在标题栏根上或组件下面。");
                }
                ("tool", _) => {
                    return fail("工具只能放在标题栏根上、组件或模块下面。");
                }
                _ => Some(node),
            }
        }
        // 根上直接放模块或工具时，它就相当于标题栏的一个组件。
        None => None,
    };

    // 同一层里重名的组件/模块没有意义；工具允许重复（用户要同一个工具出现在
    // 两个模块里），重复只提示，不拦。组件和模块都会在标题栏上长成一枚菜单，
    // 所以它们的名字放在一起查重。
    if kind != "tool" {
        let same: i64 = conn.query_row(
            "SELECT COUNT(*) FROM extension_titlebar
              WHERE kind IN ('component', 'module') AND label = ?1
                AND parent_id IS ?2",
            params![label, parent.as_ref().map(|p| p.id.as_str())],
            |r| r.get(0),
        )?;
        if same > 0 {
            return fail(format!("这一层已经有叫「{label}」的组件或模块了。"));
        }
    }

    let id = if kind == "component" {
        // 组件的 ref_id 就是它自己的 id：组件是标题栏自己的容器，不引用扩展包。
        let id = db::new_id();
        let node = TitlebarNode {
            id: id.clone(),
            parent_id: None,
            kind: kind.to_string(),
            ref_id: id.clone(),
            label: label.to_string(),
            sort: next_sort(conn, None)?,
        };
        insert_node(conn, &node)?;
        return Ok(node);
    } else {
        db::new_id()
    };

    let node = TitlebarNode {
        id,
        parent_id: parent.as_ref().map(|p| p.id.clone()),
        kind: kind.to_string(),
        ref_id: ref_id.to_string(),
        label: label.to_string(),
        sort: next_sort(conn, parent.as_ref().map(|p| p.id.as_str()))?,
    };
    insert_node(conn, &node)?;
    Ok(node)
}

fn insert_node(conn: &Connection, node: &TitlebarNode) -> Result<()> {
    conn.execute(
        "INSERT INTO extension_titlebar
             (id, parent_id, kind, ref_id, label, sort, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            node.id,
            node.parent_id,
            node.kind,
            node.ref_id,
            node.label,
            node.sort,
            db::now_ms()
        ],
    )?;
    Ok(())
}

fn next_sort(conn: &Connection, parent_id: Option<&str>) -> Result<i64> {
    let next: i64 = conn.query_row(
        "SELECT COALESCE(MAX(sort), -1) + 1 FROM extension_titlebar WHERE parent_id IS ?1",
        params![parent_id],
        |r| r.get(0),
    )?;
    Ok(next)
}

fn valid_label(label: &str) -> Result<&str> {
    let label = label.trim();
    if label.is_empty() {
        return fail("标题栏节点的名字不能为空。");
    }
    if label.chars().count() > MAX_TITLEBAR_LABEL {
        return fail(format!("标题栏节点的名字最长 {MAX_TITLEBAR_LABEL} 个字符。"));
    }
    if label.chars().any(char::is_control) {
        return fail("标题栏节点的名字不能包含控制字符。");
    }
    Ok(label)
}

/// 改名只改显示名，不动 `ref_id`（引用的是哪个扩展/模块不能靠改名改掉）。
///
/// 工具节点的名字和图标跟扩展包走，标题栏里只能改组件和模块名。
pub fn titlebar_rename(conn: &Connection, id: &str, label: &str) -> Result<TitlebarNode> {
    let label = valid_label(label)?;
    let node = titlebar_node(conn, id)?
        .ok_or_else(|| crate::error::KivaiError::Msg("标题栏节点不存在。".into()))?;
    if node.is_tool() {
        return fail("工具的名字和图标跟扩展包走，不能在标题栏里改。");
    }
    conn.execute(
        "UPDATE extension_titlebar SET label = ?2 WHERE id = ?1",
        params![id, label],
    )?;
    Ok(TitlebarNode {
        label: label.to_string(),
        ..node
    })
}

/// 删一个节点，连同它下面的所有节点。扩展包和文件一个都不动。
pub fn titlebar_delete(conn: &Connection, id: &str) -> Result<()> {
    let n = conn.execute(
        "WITH RECURSIVE sub(id) AS (
             SELECT id FROM extension_titlebar WHERE id = ?1
             UNION ALL
             SELECT t.id FROM extension_titlebar t JOIN sub ON t.parent_id = sub.id
         )
         DELETE FROM extension_titlebar WHERE id IN (SELECT id FROM sub)",
        params![id],
    )?;
    if n == 0 {
        return fail("标题栏节点不存在。");
    }
    Ok(())
}

/// 同一层重新排序。`ids` 必须正好是这一层的全部节点（不重不漏），顺序即新顺序。
pub fn titlebar_reorder(conn: &Connection, parent_id: Option<&str>, ids: &[String]) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id FROM extension_titlebar WHERE parent_id IS ?1 ORDER BY sort, rowid",
    )?;
    let rows = stmt.query_map(params![parent_id], |r| r.get::<_, String>(0))?;
    let mut existing = Vec::new();
    for row in rows {
        existing.push(row?);
    }
    if existing.len() != ids.len() {
        return fail("这一层的节点已经变了，请刷新后再排序。");
    }
    let want: HashSet<&str> = ids.iter().map(String::as_str).collect();
    if want.len() != ids.len() || !existing.iter().all(|id| want.contains(id.as_str())) {
        return fail("排序列表和这一层的节点对不上，请刷新后再试。");
    }
    for (i, id) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE extension_titlebar SET sort = ?2 WHERE id = ?1",
            params![id, i as i64],
        )?;
    }
    Ok(())
}

/// 这个工具已经在标题栏的哪些位置。重复添加只提示、不拦。
pub fn titlebar_tool_locations(conn: &Connection, extension_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT t.label, p.label
           FROM extension_titlebar t
           LEFT JOIN extension_titlebar p ON p.id = t.parent_id
          WHERE t.kind = 'tool' AND t.ref_id = ?1
          ORDER BY t.created_at, t.sort, t.rowid",
    )?;
    let rows = stmt.query_map(params![extension_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (label, parent) = row?;
        out.push(match parent {
            Some(p) => format!("{p} / {label}"),
            None => label,
        });
    }
    Ok(out)
}

// ─────────────────────────── 外部关联包 ───────────────────────────

/// 所有关联记录，按添加顺序。
pub fn linked_list(conn: &Connection) -> Result<Vec<LinkedPackage>> {
    let mut stmt = conn.prepare(
        "SELECT extension_id, kind, root
           FROM extension_registry
          ORDER BY added_at, rowid",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(LinkedPackage {
            extension_id: row.get(0)?,
            kind: row.get(1)?,
            root: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 记一条关联。调用方负责先校验包、确认 id 没被占用。
pub fn linked_add(
    conn: &Connection,
    extension_id: &str,
    kind: &str,
    root: &str,
) -> Result<()> {
    if !matches!(kind, "tool" | "plugin") {
        return fail("关联的扩展种类只能是 tool 或 plugin。");
    }
    if root.trim().is_empty() || root.chars().count() > MAX_LINKED_ROOT_CHARS {
        return fail(format!(
            "关联路径不能为空，最长 {MAX_LINKED_ROOT_CHARS} 个字符。"
        ));
    }
    let total: i64 =
        conn.query_row("SELECT COUNT(*) FROM extension_registry", [], |r| r.get(0))?;
    if total as usize >= MAX_LINKED_PACKAGES {
        return fail(format!("最多关联 {MAX_LINKED_PACKAGES} 个外部扩展包。"));
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM extension_registry WHERE extension_id = ?1",
            params![extension_id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return fail(format!(
            "扩展「{extension_id}」已经关联过了；先移除旧的，或者改这个包的 id。"
        ));
    }
    conn.execute(
        "INSERT INTO extension_registry (extension_id, kind, root, added_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![extension_id, kind, root, db::now_ms()],
    )?;
    Ok(())
}

/// 把一条关联记录的根从 `from` 改到 `to`；没有正指着 `from` 的记录就什么都不做。
///
/// 迁移旧的工作目录包时用：包被复制进全局扩展目录后，旧关联不能继续指着工作
/// 目录里那份，否则管理器会把它报成「被同 id 的包覆盖」。
pub fn linked_repoint(conn: &Connection, id: &str, from: &str, to: &str) -> Result<()> {
    conn.execute(
        "UPDATE extension_registry SET root = ?3
          WHERE extension_id = ?1 AND root = ?2",
        params![id, from, to],
    )?;
    Ok(())
}

/// 管理器里「移除工具/插件」的持久标记。
///
/// 外部关联包删掉关联行就不会再出现；扫描目录里的包没有关联行，不记一笔
/// 的话下次加载又会被发现。标记只看扩展 id；重新通过「+」添加同一个包时清掉。
const REMOVED_PREFIX: &str = "ext.removed.";

#[cfg(test)]
pub fn extension_removed(conn: &Connection, id: &str) -> Result<bool> {
    Ok(db::get_meta(conn, &format!("{REMOVED_PREFIX}{id}"))?.is_some())
}

/// 当前被用户从管理器移除、加载时要跳过的扩展 id。
pub fn removed_ids(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT key FROM meta WHERE key LIKE ?1")?;
    let rows = stmt.query_map(params![format!("{REMOVED_PREFIX}%")], |row| {
        row.get::<_, String>(0)
    })?;
    let mut out = HashSet::new();
    for row in rows {
        if let Some(id) = row?.strip_prefix(REMOVED_PREFIX) {
            out.insert(id.to_string());
        }
    }
    Ok(out)
}

/// 重新添加这个包时解除移除标记。
pub fn allow_extension(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![format!("{REMOVED_PREFIX}{id}")],
    )?;
    Ok(())
}

/// 在调用方的事务里把一个扩展从管理器里抹掉。
///
/// 删关联行、模块成员、标题栏工具引用和旧版「清单模块已登记」标记，并记下移除
/// 标记；插件开关和扩展私有存储保留。**不动磁盘文件。**
///
/// MCP 的首次启用确认也一起清掉：同 id 的包从另一个目录重新关联进来时，
/// 不能继承上一次对另一份命令的确认。
fn forget_extension_tx(tx: &Connection, id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM extension_registry WHERE extension_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM extension_module_members WHERE extension_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM extension_links WHERE extension_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM extension_titlebar WHERE kind = 'tool' AND ref_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![format!("ext.links_seeded.{id}")],
    )?;
    mcp_approval_clear(tx, id)?;
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, '1')",
        params![format!("{REMOVED_PREFIX}{id}")],
    )?;
    Ok(())
}

/// 把一个自建扩展从管理器里移除。开元扩展由命令层直接拒绝。
pub fn forget_extension(conn: &Connection, id: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    forget_extension_tx(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// 清掉一个**已从发布包里删除**的内置扩展留下的库内状态。
///
/// 和 `forget_extension` 有两处不同：开关行也一起删（老库里 `kivai_mcp` 的
/// `enabled` 已经没人读，留着只会让面板层继续把它当成一张卡），并且不写移除
/// 标记——这个 id 不会再出现，标记没有意义。NSIS 只负责删磁盘文件，库里的
/// 残留靠这里兜底。
pub fn drop_obsolete_extension(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_module_members WHERE extension_id = ?1",
        params![id],
    )?;
    conn.execute(
        "DELETE FROM extension_settings WHERE extension_id = ?1",
        params![id],
    )?;
    mcp_approval_clear(conn, id)?;
    Ok(())
}

// ─────────────────────────── 扩展模块 ───────────────────────────

/// 一个扩展模块。`kind` 决定它只收工具还是只收插件；两套模块互不相通。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionModule {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub built_in: bool,
    /// 自建区里的锁定模块（当前只有「MCP（自建）」）。不能改名/删除，
    /// 成员不能被拖出去，其它包也不能拖进来。只影响界面和归属。
    pub locked: bool,
}

fn valid_module_kind(kind: &str) -> Result<&str> {
    let kind = kind.trim();
    if matches!(kind, "tool" | "plugin") {
        Ok(kind)
    } else {
        fail("模块类型只能是 tool 或 plugin。")
    }
}

fn valid_module_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return fail("模块名不能为空。");
    }
    if name.chars().count() > MAX_MODULE_CHARS {
        return fail(format!("模块名最长 {MAX_MODULE_CHARS} 个字符。"));
    }
    if name.chars().any(char::is_control) {
        return fail("模块名不能包含控制字符。");
    }
    Ok(name)
}

fn module_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExtensionModule> {
    Ok(ExtensionModule {
        id: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        built_in: row.get::<_, i64>(3)? != 0,
        locked: row.get::<_, i64>(4)? != 0,
    })
}

/// 全部模块。内置的排前面，按发布清单里的顺序；其余按创建顺序。
///
/// `sort_order` 只对内置模块有意义（用户模块恒为 0），所以它排在 `built_in`
/// 之后、`created_at` 之前：内置那一段按清单排，用户那一段仍按创建先后。
pub fn module_list(conn: &Connection) -> Result<Vec<ExtensionModule>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, name, built_in, locked
           FROM extension_modules
          ORDER BY built_in DESC, sort_order, created_at, rowid",
    )?;
    let rows = stmt.query_map([], module_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 把内置模块的顺序写成发布清单里的下标。
///
/// 只动 `built_in = 1`：用户模块的顺序是「谁先建谁在前」，不能被发布方清单
/// 挤到前面去。清单里有、库里没有的 id（同步时撞名被跳过）静默略过——它们
/// 本来就不该出现在面板上。
pub(crate) fn set_builtin_module_order_in(
    conn: &Connection,
    kind: &str,
    ids: &[String],
) -> Result<()> {
    let kind = valid_module_kind(kind)?;
    for (index, id) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE extension_modules SET sort_order = ?2
              WHERE id = ?1 AND kind = ?3 AND built_in = 1 AND sort_order != ?2",
            params![id, index as i64, kind],
        )?;
    }
    Ok(())
}

/// 一次性迁移：把标题栏里某个模块节点的**旧快照名**改掉。
///
/// 标题栏节点是快照（面板改名不回溯），只有「CLI → 基础」这种发布方自己
/// 改名的情况要顺手迁一次，否则老用户拖上去的「CLI」会一直留着。只精确匹配
/// `kind = 'module'`、这个模块 id、这个旧名字，别的一概不碰。
pub(crate) fn rename_titlebar_labels_in(
    conn: &Connection,
    ref_id: &str,
    old_label: &str,
    new_label: &str,
) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE extension_titlebar SET label = ?3
          WHERE kind = 'module' AND ref_id = ?1 AND label = ?2",
        params![ref_id, old_label, new_label],
    )?)
}

pub fn module_get(conn: &Connection, id: &str) -> Result<Option<ExtensionModule>> {
    Ok(conn
        .query_row(
            "SELECT id, kind, name, built_in, locked FROM extension_modules WHERE id = ?1",
            params![id],
            module_row,
        )
        .optional()?)
}

/// 按「类型 + 名字」找模块；没有就建一个用户模块。
fn ensure_module(conn: &Connection, kind: &str, name: &str) -> Result<ExtensionModule> {
    let kind = valid_module_kind(kind)?;
    let name = valid_module_name(name)?;
    if let Some(m) = conn
        .query_row(
            "SELECT id, kind, name, built_in, locked
               FROM extension_modules WHERE kind = ?1 AND name = ?2",
            params![kind, name],
            module_row,
        )
        .optional()?
    {
        return Ok(m);
    }
    conn.execute(
        "INSERT OR IGNORE INTO extension_modules
             (id, kind, name, built_in, created_at)
         VALUES (?1, ?2, ?3, 0, ?4)",
        params![db::new_id(), kind, name, db::now_ms()],
    )?;
    conn.query_row(
        "SELECT id, kind, name, built_in, locked
           FROM extension_modules WHERE kind = ?1 AND name = ?2",
        params![kind, name],
        module_row,
    )
    .optional()?
    .ok_or_else(|| crate::error::KivaiError::Msg("建模块失败：插入后找不到它。".into()))
}

/// 保证两套默认模块存在，并把旧库里的旧名字迁过来。
///
/// 内置模块（当前是 MCP）的清单归发布方配置管，见 [`ensure_default_modules_with`]。
pub fn ensure_default_modules(conn: &Connection) -> Result<()> {
    ensure_default_modules_with(conn, true)
}

/// 同上，但可以由调用方决定要不要先建 MCP 两个固定模块。
///
/// 有 `builtin-modules.json` 时传 `false`：内置模块的增删改完全以那份清单为
/// 准，配置里没写 MCP 就不该被这里偷偷建回来。默认模块「未分类」仍然总是
/// 存在——它只在有包落进去时显示；用户自己改过名的默认模块保留。
pub fn ensure_default_modules_with(conn: &Connection, with_builtin: bool) -> Result<()> {
    // 内置模块按固定 id 强制使用当前名字。
    if with_builtin {
        for (id, kind, name) in [
            (BUILTIN_TOOL_MODULE_ID, "tool", BUILTIN_TOOL_MODULE),
            (BUILTIN_PLUGIN_MODULE_ID, "plugin", BUILTIN_PLUGIN_MODULE),
        ] {
            conn.execute(
                "INSERT OR IGNORE INTO extension_modules
                     (id, kind, name, built_in, created_at)
                 VALUES (?1, ?2, ?3, 1, 0)",
                params![id, kind, name],
            )?;
            // `OR IGNORE` 只防极端情况下用户先占了新名字；正常老库会直接改名。
            conn.execute(
                "UPDATE OR IGNORE extension_modules SET name = ?1 WHERE id = ?2",
                params![name, id],
            )?;
        }
    }

    // 默认模块允许用户改名，所以只迁移仍然叫旧默认名的那些行。
    for (id, kind, name, legacy) in [
        (
            DEFAULT_TOOL_MODULE_ID,
            "tool",
            DEFAULT_TOOL_MODULE,
            ["自定义工具", "扩展工具"],
        ),
        (
            DEFAULT_PLUGIN_MODULE_ID,
            "plugin",
            DEFAULT_PLUGIN_MODULE,
            ["自定义插件", "扩展插件"],
        ),
    ] {
        conn.execute(
            "INSERT OR IGNORE INTO extension_modules
                 (id, kind, name, built_in, created_at)
             VALUES (?1, ?2, ?3, 0, 0)",
            params![id, kind, name],
        )?;
        conn.execute(
            "UPDATE OR IGNORE extension_modules SET name = ?1
             WHERE id = ?2 AND name IN (?3, ?4)",
            params![name, id, legacy[0], legacy[1]],
        )?;
    }
    Ok(())
}

/// 默认模块的 id。固定 id 不存在时（老库里同名模块先占了名字）按名字找。
fn default_module_id(conn: &Connection, kind: &str) -> Result<String> {
    let (id, name) = match kind {
        "tool" => (DEFAULT_TOOL_MODULE_ID, DEFAULT_TOOL_MODULE),
        "plugin" => (DEFAULT_PLUGIN_MODULE_ID, DEFAULT_PLUGIN_MODULE),
        _ => return fail("模块类型只能是 tool 或 plugin。"),
    };
    if let Some(module) = module_get(conn, id)? {
        return Ok(module.id);
    }
    Ok(ensure_module(conn, kind, name)?.id)
}

/// 按发布方配置同步某一类的内置模块：建缺失的、改名字、删没列出的。
///
/// `modules` 是 `(想用的稳定 id, 显示名)`，顺序就是创建顺序。返回「配置里的
/// id → 库里实际的模块 id」：如果某个名字已经被老版本按名字建的内置模块或
/// 用户模块占着，会像旧逻辑一样直接沿用并提升为内置，而不是硬插第二条。
///
/// 名字冲突的处理是保守的：目标稳定 id 已存在、但新名字被另一个用户模块占着
/// 时，保留旧名字而不是报错——内置模块名虽然保留，但升级不能把整个加载带崩。
#[cfg(test)]
pub fn sync_builtin_modules(
    conn: &Connection,
    kind: &str,
    modules: &[(String, String)],
) -> Result<HashMap<String, String>> {
    let tx = conn.unchecked_transaction()?;
    let actual = sync_builtin_modules_in(&tx, kind, modules)?;
    tx.commit()?;
    Ok(actual)
}

/// 单类同步的事务内版本：调用方负责提交，方便把工具和插件两段配置放在同一个
/// 事务里，配置写坏时不会只改到一半。
pub(crate) fn sync_builtin_modules_in(
    tx: &Connection,
    kind: &str,
    modules: &[(String, String)],
) -> Result<HashMap<String, String>> {
    let kind = valid_module_kind(kind)?;

    // 第一轮：按稳定 id 认领。先把 id 占住，第二轮按名字认领时就不会把
    // 别的条目已经认领的模块抢走。
    let mut resolved: Vec<(&str, String, Option<ExtensionModule>)> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    for (id, name) in modules {
        let name = valid_module_name(name)?;
        let existing = match module_get(tx, id)? {
            // 锁定模块不属于内置模块体系，不能按 id 认领。
            Some(module) if module.locked => None,
            Some(module) => {
                if module.kind != kind {
                    return fail(format!(
                        "内置模块 id「{id}」已经被{}模块占用。",
                        if module.kind == "tool" { "工具" } else { "插件" }
                    ));
                }
                claimed.insert(module.id.clone());
                Some(module)
            }
            None => None,
        };
        resolved.push((id.as_str(), name.to_string(), existing));
    }

    // 第二轮：没有稳定 id 的条目按名字认领老库里的内置模块或同名用户模块。
    // 老库按清单模块名建的行沿用它的 id，成员关系和标题栏引用都不断。
    for (_, name, existing) in &mut resolved {
        if existing.is_some() {
            continue;
        }
        if let Some(module) = tx
            .query_row(
                "SELECT id, kind, name, built_in, locked
                   FROM extension_modules WHERE kind = ?1 AND name = ?2",
                params![kind, name.as_str()],
                module_row,
            )
            .optional()?
        {
            // 「未分类」是用户包的桶，不能因为重名被收编成内置模块；否则
            // `ensure_user_package_module` 会把用户包从只读模块里清出去。
            let is_default =
                module.id == DEFAULT_TOOL_MODULE_ID || module.id == DEFAULT_PLUGIN_MODULE_ID;
            if !is_default && !module.locked && !claimed.contains(&module.id) {
                claimed.insert(module.id.clone());
                *existing = Some(module);
            }
        }
    }

    // 删掉这一类的内置模块里没被任何条目认领的，连同成员关系。标题栏里的
    // 模块是快照，不跟着删。
    let existing_builtin: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM extension_modules WHERE kind = ?1 AND built_in = 1",
        )?;
        let rows = stmt.query_map(params![kind], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in existing_builtin {
        if !claimed.contains(&id) {
            tx.execute(
                "DELETE FROM extension_module_members WHERE module_id = ?1",
                params![id],
            )?;
            tx.execute(
                "DELETE FROM extension_modules WHERE id = ?1",
                params![id],
            )?;
        }
    }

    // 改名分成两段：先把要改的行换成用户建不出来的临时名，再落最终名。
    // 这样两个模块互换名字时不会撞上 `(kind, name)` 唯一索引。新名字如果被
    // 一个没人认领的用户模块占着，就保留旧名（下一段按旧名继续用）。
    let mut renames: Vec<(String, String)> = Vec::new();
    for (_, name, existing) in &resolved {
        let Some(module) = existing else {
            continue;
        };
        if &module.name == name {
            continue;
        }
        let holder: Option<(String, i64)> = tx
            .query_row(
                "SELECT id, built_in FROM extension_modules
                  WHERE kind = ?1 AND name = ?2",
                params![kind, name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let taken_by_user = match &holder {
            Some((other, 0)) => other != &module.id,
            _ => false,
        };
        if !taken_by_user {
            renames.push((module.id.clone(), name.clone()));
        }
    }
    for (index, (id, _)) in renames.iter().enumerate() {
        tx.execute(
            "UPDATE extension_modules SET name = ?2 WHERE id = ?1",
            params![id, format!("\u{1}kivai-rename-{index}")],
        )?;
    }
    for (id, name) in &renames {
        tx.execute(
            "UPDATE extension_modules SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
    }

    // 收尾：认领到的模块标成只读；剩下的按稳定 id 新建。
    let mut actual = HashMap::new();
    for (id, name, existing) in resolved {
        let actual_id = if let Some(module) = existing {
            tx.execute(
                "UPDATE extension_modules SET built_in = 1 WHERE id = ?1",
                params![module.id],
            )?;
            module.id
        } else {
            let holder: Option<String> = tx
                .query_row(
                    "SELECT id FROM extension_modules
                      WHERE kind = ?1 AND name = ?2",
                    params![kind, name],
                    |row| row.get(0),
                )
                .optional()?;
            if holder.is_some() {
                return fail(format!("内置模块「{name}」和现有模块重名。"));
            }
            tx.execute(
                "INSERT INTO extension_modules (id, kind, name, built_in, created_at)
                 VALUES (?1, ?2, ?3, 1, ?4)",
                params![id, kind, name, db::now_ms()],
            )?;
            id.to_string()
        };
        actual.insert(id.to_string(), actual_id);
    }

    Ok(actual)
}

/// 按发布方配置重建一个内置包的模块归属。
///
/// 每次都整体替换：配置里去掉的模块自然脱落，不会留下旧成员关系。只接受同类
/// 的内置模块；配置指向不存在/类型不对的模块时直接拒绝，由调用方回退旧行为。
pub fn replace_builtin_module_memberships(
    conn: &Connection,
    extension_id: &str,
    kind: &str,
    module_ids: &[String],
) -> Result<()> {
    let kind = valid_module_kind(kind)?;
    let tx = conn.unchecked_transaction()?;
    for module_id in module_ids {
        let Some(module) = module_get(&tx, module_id)? else {
            return fail(format!("内置模块「{module_id}」不存在。"));
        };
        if module.kind != kind || !module.built_in {
            return fail(format!("内置包不能放进模块「{}」。", module.name));
        }
    }
    tx.execute(
        "DELETE FROM extension_module_members WHERE extension_id = ?1",
        params![extension_id],
    )?;
    for module_id in module_ids {
        tx.execute(
            "INSERT OR IGNORE INTO extension_module_members
                 (extension_id, module_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![extension_id, module_id, db::now_ms()],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// 保证一个用户包要么落在真正的模块里，要么直接挂在分类下。
///
/// 用户包不能待在内置模块或类型不对的模块里；加载时顺手清掉旧版本/手改库
/// 留下的这类关系。「未分类」默认模块就是面板二级层级下直接放工具的桶：
/// - 已经在某个自建模块里 → 清掉默认模块里的旧关系（同一件工具不出现两次）；
/// - 哪儿都不在 → 落到默认模块，面板把它画在「自建工具/自建插件」这一层。
pub fn ensure_user_package_module(
    conn: &Connection,
    extension_id: &str,
    kind: &str,
) -> Result<()> {
    let kind = valid_module_kind(kind)?;
    conn.execute(
        "DELETE FROM extension_module_members
          WHERE extension_id = ?1
            AND module_id IN (
                SELECT id FROM extension_modules
                 WHERE built_in = 1 OR kind <> ?2
            )",
        params![extension_id, kind],
    )?;
    let default_id = default_module_id(conn, kind)?;
    let in_real_module: i64 = conn.query_row(
        "SELECT COUNT(*)
           FROM extension_module_members
          WHERE extension_id = ?1
            AND module_id IN (
                SELECT id FROM extension_modules
                 WHERE kind = ?2 AND built_in = 0 AND id <> ?3
            )",
        params![extension_id, kind, default_id],
        |r| r.get(0),
    )?;
    if in_real_module > 0 {
        conn.execute(
            "DELETE FROM extension_module_members
              WHERE extension_id = ?1 AND module_id = ?2",
            params![extension_id, default_id],
        )?;
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO extension_module_members
             (extension_id, module_id, created_at)
         VALUES (?1, ?2, ?3)",
        params![extension_id, default_id, db::now_ms()],
    )?;
    Ok(())
}

/// 用户新建模块。名字在同一套（工具/插件）里不能重复。
pub fn module_add(conn: &Connection, kind: &str, name: &str) -> Result<ExtensionModule> {
    let kind = valid_module_kind(kind)?;
    let name = valid_module_name(name)?;
    // 锁定模块不算用户名额：用户删不掉它，也不该因为它少建一个模块。
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM extension_modules WHERE kind = ?1 AND locked = 0",
        params![kind],
        |r| r.get(0),
    )?;
    if count as usize >= MAX_MODULES_PER_KIND {
        return fail(format!(
            "{}模块最多 {MAX_MODULES_PER_KIND} 个。",
            if kind == "tool" { "工具" } else { "插件" }
        ));
    }
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM extension_modules WHERE kind = ?1 AND name = ?2",
        params![kind, name],
        |r| r.get(0),
    )?;
    if exists > 0 {
        return fail(format!("这一套里已经有叫「{name}」的模块了。"));
    }
    let id = db::new_id();
    conn.execute(
        "INSERT INTO extension_modules (id, kind, name, built_in, created_at)
         VALUES (?1, ?2, ?3, 0, ?4)",
        params![id, kind, name, db::now_ms()],
    )?;
    Ok(ExtensionModule {
        id,
        kind: kind.to_string(),
        name: name.to_string(),
        built_in: false,
        locked: false,
    })
}

/// 改名只改模块自己；成员关系按 id 走，不会散。内置模块不能改名。
pub fn module_rename(conn: &Connection, id: &str, name: &str) -> Result<ExtensionModule> {
    let module = module_get(conn, id)?
        .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()))?;
    if module.built_in {
        return fail("内置模块不能改名。");
    }
    if module.locked {
        return fail("这个模块是固定模块，不能改名。");
    }
    let name = valid_module_name(name)?;
    let clash: i64 = conn.query_row(
        "SELECT COUNT(*) FROM extension_modules
          WHERE kind = ?1 AND name = ?2 AND id <> ?3",
        params![module.kind, name, id],
        |r| r.get(0),
    )?;
    if clash > 0 {
        return fail(format!("这一套里已经有叫「{name}」的模块了。"));
    }
    conn.execute(
        "UPDATE extension_modules SET name = ?2 WHERE id = ?1",
        params![id, name],
    )?;
    Ok(ExtensionModule {
        name: name.to_string(),
        ..module
    })
}

/// 一个模块里的扩展 id，按加入顺序。
pub fn module_members(conn: &Connection, module_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT extension_id FROM extension_module_members
          WHERE module_id = ?1 ORDER BY rowid",
    )?;
    let rows = stmt.query_map(params![module_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 模块成员顺序在库里的 meta 键（值是扩展 id 的 JSON 数组）。
fn module_order_key(module_id: &str) -> String {
    format!("ext.moduleOrder.{module_id}")
}

/// 一个模块里卡片的显示顺序：保存过的顺序优先，其余按 `natural`（发现顺序）补齐。
///
/// `natural` 只包含当前真实成员。没手动排过序的模块（包括开元模块）完全按
/// `natural` 走，和面板一直以来的显示顺序一致；保存过的排序里失效/过期的 id
/// 会被丢掉，新加进来的成员补在末尾。
pub fn module_member_order(
    conn: &Connection,
    module_id: &str,
    natural: &[String],
) -> Result<Vec<String>> {
    let stored: Vec<String> = match db::get_meta(conn, &module_order_key(module_id))? {
        Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        None => Vec::new(),
    };
    let valid: HashSet<&str> = natural.iter().map(String::as_str).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in stored {
        if valid.contains(id.as_str()) && seen.insert(id.clone()) {
            out.push(id);
        }
    }
    for id in natural {
        if seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    Ok(out)
}

/// 保存模块成员顺序。只认当前真实成员；没提到的成员按 `natural` 顺序补在末尾。
pub fn module_member_order_save(
    conn: &Connection,
    module_id: &str,
    natural: &[String],
    entries: &[String],
) -> Result<Vec<String>> {
    let valid: HashSet<&str> = natural.iter().map(String::as_str).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in entries {
        if valid.contains(id.as_str()) && seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    for id in natural {
        if seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    db::set_meta(
        conn,
        &module_order_key(module_id),
        &serde_json::to_string(&out)?,
    )?;
    Ok(out)
}

/// 删除一个自建模块，连同它下面的所有扩展一起从管理器里移除。
///
/// 内置模块拒绝。返回被移除的扩展 id，调用方用来关掉已经打开的工具窗口。
/// 扩展文件不动；扫描目录里的包靠移除标记继续隐藏。
pub fn module_delete(conn: &Connection, module_id: &str) -> Result<(ExtensionModule, Vec<String>)> {
    let module = module_get(conn, module_id)?
        .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()))?;
    if module.built_in {
        return fail("内置模块不能删除。");
    }
    if module.locked {
        return fail("这个模块是固定模块，不能删除。");
    }
    let members = module_members(conn, module_id)?;
    let tx = conn.unchecked_transaction()?;
    for id in &members {
        forget_extension_tx(&tx, id)?;
    }
    tx.execute(
        "DELETE FROM extension_modules WHERE id = ?1",
        params![module_id],
    )?;
    tx.commit()?;
    Ok((module, members))
}

/// 自建区里那个锁定模块在不在（当前只有「MCP（自建）」）。
///
/// 生产路径都是先 `module_get` 再直接看 `.locked`，用不上这次查询；留着是给
/// 测试断言的。
#[cfg(test)]
pub fn module_is_locked(conn: &Connection, module_id: &str) -> Result<bool> {
    Ok(module_get(conn, module_id)?.is_some_and(|m| m.locked))
}

/// 保证「MCP（自建）」存在并返回它。
///
/// 老库里可能已经有一个同名用户模块（用户自己建的），直接把它标成锁定继续用，
/// 不另建一条——`(kind, name)` 唯一索引不允许两条同名。名字被内置模块占着时
/// 依次尝试带后缀的名字。任何情况下都不让 UNIQUE 失败冒到加载流程里。
pub fn ensure_locked_mcp_module(conn: &Connection) -> Result<ExtensionModule> {
    if let Some(module) = conn
        .query_row(
            "SELECT id, kind, name, built_in, locked
               FROM extension_modules
              WHERE kind = 'plugin' AND locked = 1
              ORDER BY created_at, rowid LIMIT 1",
            [],
            module_row,
        )
        .optional()?
    {
        return Ok(module);
    }

    let mut name = LOCKED_MCP_MODULE_NAME.to_string();
    let mut suffix = 2;
    loop {
        let holder: Option<ExtensionModule> = conn
            .query_row(
                "SELECT id, kind, name, built_in, locked
                   FROM extension_modules WHERE kind = 'plugin' AND name = ?1",
                params![name],
                module_row,
            )
            .optional()?;
        match holder {
            // 同名用户模块：沿用（只可能发生在第一个候选名上，后缀名是我们刚挑的）。
            Some(module) if !module.built_in => {
                conn.execute(
                    "UPDATE extension_modules SET locked = 1 WHERE id = ?1",
                    params![module.id],
                )?;
                return Ok(ExtensionModule {
                    locked: true,
                    ..module
                });
            }
            // 同名内置模块：换一个后缀名。
            Some(_) => {
                name = format!("{LOCKED_MCP_MODULE_NAME}{suffix}");
                suffix += 1;
                if suffix > 99 {
                    return fail("建「MCP（自建）」模块失败：找不到可用的名字。");
                }
            }
            None => break,
        }
    }

    let id = db::new_id();
    conn.execute(
        "INSERT INTO extension_modules (id, kind, name, built_in, locked, created_at)
         VALUES (?1, 'plugin', ?2, 0, 1, ?3)",
        params![id, name, db::now_ms()],
    )?;
    Ok(ExtensionModule {
        id,
        kind: "plugin".to_string(),
        name,
        built_in: false,
        locked: true,
    })
}

/// 把一个本地 MCP 插件钉进锁定模块。
///
/// 先清掉它其它模块归属：一台 MCP 服务器只该出现在一个地方。绕过 `link_add`
/// 的锁定检查——安装/发现流程是唯一合法的放行入口。
pub fn pin_mcp_package(conn: &Connection, extension_id: &str) -> Result<()> {
    let module = ensure_locked_mcp_module(conn)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM extension_module_members WHERE extension_id = ?1",
        params![extension_id],
    )?;
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM extension_module_members WHERE module_id = ?1",
        params![module.id],
        |r| r.get(0),
    )?;
    if count as usize >= MAX_MODULE_MEMBERS {
        return fail(format!(
            "「{}」最多放 {MAX_MODULE_MEMBERS} 个插件。",
            module.name
        ));
    }
    tx.execute(
        "INSERT OR IGNORE INTO extension_module_members
             (extension_id, module_id, created_at)
         VALUES (?1, ?2, ?3)",
        params![extension_id, module.id, db::now_ms()],
    )?;
    tx.commit()?;
    Ok(())
}

/// 这个扩展现在钉在哪个固定模块里（没有就是 `None`）。
///
/// 钉住之后，拖拽、模块「＋」、挪到分类下都得挡住：一张 MCP 插件卡只该出现
/// 在「MCP（自建）」一处。运行时判据不看它，这里只维护界面归属。
fn pinned_module_id(conn: &Connection, extension_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT m.id
               FROM extension_module_members l
               JOIN extension_modules m ON m.id = l.module_id
              WHERE l.extension_id = ?1 AND m.locked = 1
              LIMIT 1",
            params![extension_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// 插件不再声明 `mcp` 时，把它从锁定模块里放出来（下一次发现会落回默认模块）。
pub fn unpin_mcp_package(conn: &Connection, extension_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_module_members
          WHERE extension_id = ?1
            AND module_id IN (SELECT id FROM extension_modules WHERE locked = 1)",
        params![extension_id],
    )?;
    Ok(())
}

/// 把一个扩展加进模块。类型必须对得上（工具模块只收工具）。
pub fn link_add(
    conn: &Connection,
    extension_id: &str,
    extension_kind: &str,
    module_id: &str,
) -> Result<ExtensionModule> {
    let module = module_get(conn, module_id)?
        .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()))?;
    // 锁定模块的成员只能由安装/发现流程放进去（见 `pin_mcp_package`）。
    // 用户拖拽、模块「＋」和 `<` 换模块都走这里，统一挡在门外。
    if module.locked {
        return fail("这个模块是固定模块，包由安装流程自动放进来，不能手动添加。");
    }
    // 已经钉在固定模块里的插件不能再挂到别处。安装完 MCP 插件后，面板会
    // 立刻刷新并把它钉进「MCP（自建）」；这一道挡住紧接着的「放进某某模块」。
    if pinned_module_id(conn, extension_id)?.is_some() {
        return fail("这张 MCP 插件卡固定在「MCP（自建）」里，不能挂到别的模块。");
    }
    if module.kind != valid_module_kind(extension_kind)? {
        return fail(format!(
            "「{}」是{}模块，只能放{}。",
            module.name,
            if module.kind == "tool" { "工具" } else { "插件" },
            if module.kind == "tool" { "工具" } else { "插件" }
        ));
    }
    // 「未分类」是二级层级下直接放工具的桶。工具一旦进了真正的模块，就离开桶，
    // 免得面板里同一件工具既挂在分类下、又出现在模块里。
    let default_id = default_module_id(conn, valid_module_kind(extension_kind)?)?;
    if module.id != default_id {
        conn.execute(
            "DELETE FROM extension_module_members
              WHERE extension_id = ?1 AND module_id = ?2",
            params![extension_id, default_id],
        )?;
    }
    // 已经在里面就直接算成功。面板里的「添加」是确保成员关系，
    // 不是让用户为了一条重复记录看到报错。
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM extension_module_members
          WHERE extension_id = ?1 AND module_id = ?2",
        params![extension_id, module_id],
        |r| r.get(0),
    )?;
    if exists > 0 {
        return Ok(module);
    }
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM extension_module_members WHERE module_id = ?1",
        params![module_id],
        |r| r.get(0),
    )?;
    if count as usize >= MAX_MODULE_MEMBERS {
        return fail(format!("一个模块最多放 {MAX_MODULE_MEMBERS} 个扩展。"));
    }
    conn.execute(
        "INSERT INTO extension_module_members
             (extension_id, module_id, created_at)
         VALUES (?1, ?2, ?3)",
        params![extension_id, module_id, db::now_ms()],
    )?;
    Ok(module)
}

/// 把一个扩展从一个模块移到另一个模块（拖拽的「真移动」）。
///
/// 只动成员表：扩展包、文件、标题栏引用都不碰。目标必须存在且类型一致；
/// 先加入目标再删除来源，目标出错时来源不动。
pub fn link_move(
    conn: &Connection,
    extension_id: &str,
    extension_kind: &str,
    from_module_id: &str,
    to_module_id: &str,
) -> Result<ExtensionModule> {
    if from_module_id == to_module_id {
        return module_get(conn, to_module_id)?
            .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()));
    }
    if let Some(from) = module_get(conn, from_module_id)?
        && from.locked
    {
        return fail("固定模块里的插件不能移出去。");
    }
    let tx = conn.unchecked_transaction()?;
    let target = link_add(&tx, extension_id, extension_kind, to_module_id)?;
    tx.execute(
        "DELETE FROM extension_module_members
          WHERE extension_id = ?1 AND module_id = ?2",
        params![extension_id, from_module_id],
    )?;
    tx.commit()?;
    Ok(target)
}

/// 一个扩展现在归属的模块 id，按模块顺序。
pub fn module_ids_of(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT m.id
           FROM extension_module_members l
           JOIN extension_modules m ON m.id = l.module_id
          WHERE l.extension_id = ?1
          ORDER BY m.built_in DESC, m.created_at, m.rowid",
    )?;
    let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

// ─────────────────────── 二级层级（模块 / 直接挂在分类下的工具） ───────────────────────

/// 扩展面板二级层级上的一个条目：一个模块，或者直接挂在分类下的工具/插件。
///
/// 一级层级（开元工具/自建工具、开元插件/自建插件）不落库，由 `built_in`
/// 决定；只有「自建工具/自建插件」这一层的顺序要记下来。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Level2Entry {
    /// `module` / `extension`
    pub entry_kind: String,
    pub id: String,
}

impl Level2Entry {
    fn token(&self) -> String {
        format!("{}:{}", self.entry_kind, self.id)
    }
}

/// 「未分类」默认模块的 id（工具/插件各一个）。它是二级层级下直接放工具的桶，
/// 面板不画这个模块本身，成员直接显示成二级条目。
pub fn is_default_module_id(id: &str) -> bool {
    id == DEFAULT_TOOL_MODULE_ID || id == DEFAULT_PLUGIN_MODULE_ID
}

/// 二级条目的自然顺序：模块和根级扩展按出现时间交错排列。
///
/// 从没手动排过序时用它；排序结果里没出现的新条目也会按这个顺序补到末尾。
pub fn level2_natural(conn: &Connection, kind: &str) -> Result<Vec<Level2Entry>> {
    let kind = valid_module_kind(kind)?;
    // 先拿到默认模块（老库里可能还没建），再准备下面的语句。
    let default_id = default_module_id(conn, kind)?;
    // (created_at, 0 = 模块 / 1 = 扩展, 条目)
    let mut rows: Vec<(i64, u8, Level2Entry)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, created_at
               FROM extension_modules
              WHERE kind = ?1 AND built_in = 0 AND id <> ?2
              ORDER BY created_at, rowid",
        )?;
        let iter = stmt.query_map(params![kind, default_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in iter {
            let (id, created_at) = row?;
            rows.push((
                created_at,
                0,
                Level2Entry {
                    entry_kind: "module".into(),
                    id,
                },
            ));
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT extension_id, created_at
               FROM extension_module_members
              WHERE module_id = ?1
              ORDER BY rowid",
        )?;
        let iter = stmt.query_map(params![default_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in iter {
            let (id, created_at) = row?;
            rows.push((
                created_at,
                1,
                Level2Entry {
                    entry_kind: "extension".into(),
                    id,
                },
            ));
        }
    }
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| a.2.id.cmp(&b.2.id))
    });
    Ok(rows.into_iter().map(|(_, _, entry)| entry).collect())
}

/// 面板保存过的二级顺序（原始 token）。读坏了就当没有。
fn level2_stored(conn: &Connection, kind: &str) -> Result<Vec<String>> {
    let Some(raw) = db::get_meta(conn, &format!("ext.level2.{kind}"))? else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

/// 当前应该画出来的二级顺序：先按保存的顺序，没记录的按自然顺序补在后面。
pub fn level2_order(conn: &Connection, kind: &str) -> Result<Vec<Level2Entry>> {
    let natural = level2_natural(conn, kind)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in level2_stored(conn, kind)? {
        if !seen.insert(token.clone()) {
            continue;
        }
        if let Some(entry) = natural.iter().find(|e| e.token() == token) {
            out.push(entry.clone());
        }
    }
    for entry in natural {
        if seen.insert(entry.token()) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// 保存二级顺序。只认当前真实存在的条目；界面还没读到的新条目补在末尾，
/// 不认识的 token 丢掉——一次排序不该把刚加的模块或工具排没了。
pub fn level2_save(conn: &Connection, kind: &str, entries: &[Level2Entry]) -> Result<()> {
    let natural = level2_natural(conn, kind)?;
    let valid: HashSet<String> = natural.iter().map(Level2Entry::token).collect();
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for entry in entries {
        let token = entry.token();
        if !valid.contains(&token) || !seen.insert(token.clone()) {
            continue;
        }
        tokens.push(token);
    }
    for entry in natural {
        let token = entry.token();
        if seen.insert(token.clone()) {
            tokens.push(token);
        }
    }
    db::set_meta(
        conn,
        &format!("ext.level2.{kind}"),
        &serde_json::to_string(&tokens)?,
    )
}

/// 把一个条目插到二级顺序的第 `index` 位（越界就放末尾）。
fn level2_insert(
    conn: &Connection,
    kind: &str,
    entry: Level2Entry,
    index: usize,
) -> Result<()> {
    let mut entries = level2_order(conn, kind)?;
    entries.retain(|e| !(e.entry_kind == entry.entry_kind && e.id == entry.id));
    let at = index.min(entries.len());
    entries.insert(at, entry);
    level2_save(conn, kind, &entries)
}

/// 把一个扩展挪到二级层级（「自建工具/自建插件」下面直接放）。
///
/// 根级和模块互斥：挪到根上等于离开所有模块。`index` 是落点，按当前二级
/// 顺序插进去；`None` 表示放到末尾。
pub fn link_to_root(
    conn: &Connection,
    extension_id: &str,
    extension_kind: &str,
    index: Option<usize>,
) -> Result<()> {
    let kind = valid_module_kind(extension_kind)?;
    if pinned_module_id(conn, extension_id)?.is_some() {
        return fail("这张 MCP 插件卡固定在「MCP（自建）」里，不能挪到分类下。");
    }
    let tx = conn.unchecked_transaction()?;
    let default_id = default_module_id(&tx, kind)?;
    tx.execute(
        "DELETE FROM extension_module_members WHERE extension_id = ?1",
        params![extension_id],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO extension_module_members
             (extension_id, module_id, created_at)
         VALUES (?1, ?2, ?3)",
        params![extension_id, default_id, db::now_ms()],
    )?;
    if let Some(index) = index {
        level2_insert(
            &tx,
            kind,
            Level2Entry {
                entry_kind: "extension".into(),
                id: extension_id.to_string(),
            },
            index,
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// 把老库 `extension_links` 里按模块名记的归属迁移到新表。
///
/// 类型由调用方按当前发现的包传进来；迁移完就删掉这个扩展的老行。项目包没
/// 激活时不会被发现，它的老行先留着，等项目激活时再迁。
pub fn migrate_legacy_links(conn: &Connection, id: &str, kind: &str) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT module FROM extension_links WHERE extension_id = ?1 ORDER BY rowid",
    )?;
    let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
    let mut names = Vec::new();
    for row in rows {
        names.push(row?);
    }
    if names.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for name in &names {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MAX_MODULE_CHARS {
            continue;
        }
        let m = ensure_module(&tx, kind, name)?;
        tx.execute(
            "INSERT OR IGNORE INTO extension_module_members
                 (extension_id, module_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![id, m.id, db::now_ms()],
        )?;
    }
    tx.execute(
        "DELETE FROM extension_links WHERE extension_id = ?1",
        params![id],
    )?;
    tx.commit()?;
    Ok(())
}

/// 插件现在开没开。没有行时用清单的 `default_enabled`。
pub fn plugin_enabled(conn: &Connection, id: &str, default_enabled: bool) -> Result<bool> {
    let row: Option<i64> = conn
        .query_row(
            "SELECT enabled FROM extension_settings WHERE extension_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(row.map(|v| v != 0).unwrap_or(default_enabled))
}

/// 写开关。工具不该调这个；调用方先确认 `kind = plugin`。
pub fn set_plugin_enabled(conn: &Connection, id: &str, enabled: bool) -> Result<()> {
    conn.execute(
        "INSERT INTO extension_settings (extension_id, enabled, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(extension_id) DO UPDATE SET enabled = excluded.enabled,
                                                 updated_at = excluded.updated_at",
        params![id, if enabled { 1i64 } else { 0i64 }, db::now_ms()],
    )?;
    Ok(())
}

/// 一次本地 MCP 插件的首次启用确认。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpApproval {
    pub command_hash: String,
    pub package_root: String,
}

/// 读确认记录。没有 = 还没确认过。
pub fn mcp_approval_get(conn: &Connection, id: &str) -> Result<Option<McpApproval>> {
    Ok(conn
        .query_row(
            "SELECT command_hash, package_root
               FROM extension_mcp_approvals WHERE extension_id = ?1",
            params![id],
            |row| {
                Ok(McpApproval {
                    command_hash: row.get(0)?,
                    package_root: row.get(1)?,
                })
            },
        )
        .optional()?)
}

/// 记下一次确认。同 id 覆盖旧记录（命令或包目录变了就是新的一次确认）。
pub fn mcp_approval_set(
    conn: &Connection,
    id: &str,
    command_hash: &str,
    package_root: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO extension_mcp_approvals
             (extension_id, command_hash, package_root, approved_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(extension_id) DO UPDATE SET command_hash = excluded.command_hash,
                                                 package_root = excluded.package_root,
                                                 approved_at  = excluded.approved_at",
        params![id, command_hash, package_root, db::now_ms()],
    )?;
    Ok(())
}

/// 清掉确认。包被移除/重新关联时用，避免同 id 换来源后继承旧确认。
pub fn mcp_approval_clear(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_mcp_approvals WHERE extension_id = ?1",
        params![id],
    )?;
    Ok(())
}

/// 读一个键。没有就返回 `None`，不是空串——空串是用户真的存了空值。
pub fn storage_get(conn: &Connection, id: &str, key: &str) -> Result<Option<String>> {
    let value = conn
        .query_row(
            "SELECT value FROM extension_storage WHERE extension_id = ?1 AND key = ?2",
            params![id, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value)
}

/// 写一个键。整个扩展的存储加起来不能超过 [`STORAGE_BYTES`]。
///
/// 先算「除了这个键之外已经用掉多少」，再判这次加上去会不会超。空值也占一个
/// 键位，但算 0 字节——存储上限量的是内容，不是键名。
pub fn storage_set(conn: &Connection, id: &str, key: &str, value: &str) -> Result<()> {
    if key.is_empty() {
        return fail("存储的 key 不能为空。");
    }
    if key.chars().count() > MAX_KEY_CHARS {
        return fail(format!("存储的 key 最多 {MAX_KEY_CHARS} 个字符。"));
    }
    let used: i64 = conn.query_row(
        "SELECT COALESCE(SUM(LENGTH(CAST(value AS BLOB))), 0)
           FROM extension_storage WHERE extension_id = ?1 AND key <> ?2",
        params![id, key],
        |row| row.get(0),
    )?;
    let next = used.max(0) as usize + value.len();
    if next > STORAGE_BYTES {
        return fail(format!(
            "扩展存储最多 {} 字节；这一项写下去会用到 {} 字节。",
            STORAGE_BYTES, next
        ));
    }
    conn.execute(
        "INSERT INTO extension_storage (extension_id, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(extension_id, key) DO UPDATE SET value = excluded.value,
                                                     updated_at = excluded.updated_at",
        params![id, key, value, db::now_ms()],
    )?;
    Ok(())
}

/// 扩展当前用掉的存储字节数（按 UTF-8 字节算）。
///
/// 运行时写入前已经在 `host` 里按上限算过；这份只给测试核对总账用。
#[cfg(test)]
pub fn storage_used(conn: &Connection, id: &str) -> Result<usize> {
    let used: i64 = conn.query_row(
        "SELECT COALESCE(SUM(LENGTH(CAST(value AS BLOB))), 0)
           FROM extension_storage WHERE extension_id = ?1",
        params![id],
        |row| row.get(0),
    )?;
    Ok(used.max(0) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(
            "CREATE TABLE extension_settings (
                 extension_id TEXT PRIMARY KEY,
                 enabled INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE extension_storage (
                 extension_id TEXT NOT NULL,
                 key TEXT NOT NULL,
                 value TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (extension_id, key)
             );
             CREATE TABLE extension_modules (
                 id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 name TEXT NOT NULL,
                 built_in INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 sort_order INTEGER NOT NULL DEFAULT 0,
                 locked INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE extension_mcp_approvals (
                 extension_id TEXT PRIMARY KEY,
                 command_hash TEXT NOT NULL,
                 package_root TEXT NOT NULL,
                 approved_at INTEGER NOT NULL
             );
             CREATE UNIQUE INDEX idx_extension_modules_kind_name
                 ON extension_modules(kind, name);
             CREATE TABLE extension_module_members (
                 extension_id TEXT NOT NULL,
                 module_id TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 PRIMARY KEY (extension_id, module_id)
             );
             INSERT INTO extension_modules (id, kind, name, built_in, created_at)
             VALUES ('builtin-mcp-tool', 'tool', 'MCP', 1, 0),
                    ('builtin-mcp-plugin', 'plugin', 'MCP', 1, 0),
                    ('default-custom-tool', 'tool', '未分类', 0, 0),
                    ('default-custom-plugin', 'plugin', '未分类', 0, 0);
             CREATE TABLE extension_links (
                 extension_id TEXT NOT NULL,
                 module TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 PRIMARY KEY (extension_id, module)
             );
             CREATE TABLE extension_registry (
                 extension_id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 root TEXT NOT NULL,
                 added_at INTEGER NOT NULL
             );
             CREATE TABLE extension_titlebar (
                 id TEXT PRIMARY KEY,
                 parent_id TEXT,
                 kind TEXT NOT NULL,
                 ref_id TEXT NOT NULL,
                 label TEXT NOT NULL,
                 sort INTEGER NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .expect("schema");
        conn
    }

    #[test]
    fn switch_defaults_then_the_row_wins() {
        let c = conn();
        assert!(!plugin_enabled(&c, "notes", false).expect("default"));
        assert!(plugin_enabled(&c, "notes", true).expect("default"));
        set_plugin_enabled(&c, "notes", false).expect("set");
        assert!(!plugin_enabled(&c, "notes", true).expect("row"));
    }

    #[test]
    fn storage_round_trips_and_caps_the_whole_extension() {
        let c = conn();
        storage_set(&c, "draw", "brush", "8").expect("set");
        assert_eq!(storage_get(&c, "draw", "brush").expect("get"), Some("8".into()));
        assert_eq!(storage_get(&c, "draw", "missing").expect("get"), None);
        storage_set(&c, "draw", "note", &"x".repeat(STORAGE_BYTES - 1)).expect("up to cap");
        assert_eq!(storage_used(&c, "draw").expect("used"), STORAGE_BYTES);
        assert!(storage_set(&c, "draw", "more", "x").is_err());
        // 覆盖同一个键不额外占用。
        storage_set(&c, "draw", "note", "y").expect("replace");
        assert_eq!(storage_used(&c, "draw").expect("used"), 1 + 1);
    }

    #[test]
    fn titlebar_tree_allows_modules_and_detects_duplicates() {
        let c = conn();
        let group = titlebar_add(&c, None, "component", "扩展", "扩展").expect("component");
        let module = titlebar_add(&c, Some(&group.id), "module", "绘图", "绘图")
            .expect("module");
        let first = titlebar_add(&c, Some(&module.id), "tool", "draw", "画板")
            .expect("tool under module");
        assert_eq!(titlebar_tool_locations(&c, "draw").expect("locations"), vec![
            "绘图 / 画板".to_string()
        ]);
        // 同一个工具再加一次：允许，位置会多一条。
        titlebar_add(&c, Some(&group.id), "tool", "draw", "画板").expect("duplicate");
        assert_eq!(
            titlebar_tool_locations(&c, "draw").expect("locations").len(),
            2
        );
        assert_eq!(
            titlebar_list(&c).expect("list").len(),
            4,
            "组件 + 模块 + 两个工具"
        );
        // 删组件会把整棵子树带走，但扩展文件不在这一层。
        titlebar_delete(&c, &group.id).expect("delete");
        assert!(titlebar_list(&c).expect("list").is_empty());
        assert!(titlebar_node(&c, &first.id).expect("node").is_none());
    }

    #[test]
    fn titlebar_rejects_bad_shapes_and_reorders_siblings() {
        let c = conn();
        // 根上可以直接放工具和模块，它们各自相当于一个标题栏组件。
        let root_tool = titlebar_add(&c, None, "tool", "draw", "画板").expect("root tool");
        let root_module = titlebar_add(&c, None, "module", "m", "模块")
            .expect("root module");
        assert!(
            titlebar_add(&c, Some(&root_tool.id), "tool", "x", "X").is_err(),
            "工具下面不能再挂节点"
        );
        assert!(
            titlebar_add(&c, Some(&root_module.id), "module", "m2", "模块二").is_err(),
            "模块不能套模块"
        );

        let group = titlebar_add(&c, None, "component", "g", "扩展").expect("component");
        let module = titlebar_add(&c, Some(&group.id), "module", "m", "分组模块")
            .expect("module");
        assert!(
            titlebar_add(&c, Some(&module.id), "module", "m2", "模块二").is_err(),
            "模块不能套模块"
        );
        assert!(
            titlebar_add(&c, Some(&module.id), "tool", "draw", "画板").is_ok()
        );

        let a = titlebar_add(&c, Some(&group.id), "tool", "a", "A").expect("a");
        let b = titlebar_add(&c, Some(&group.id), "tool", "b", "B").expect("b");
        // 这一层现在是模块、a、b；倒过来。
        let roots = titlebar_list(&c).expect("list");
        let mut ids: Vec<String> = roots
            .iter()
            .filter(|n| n.parent_id.as_deref() == Some(group.id.as_str()))
            .map(|n| n.id.clone())
            .collect();
        ids.reverse();
        titlebar_reorder(&c, Some(&group.id), &ids).expect("reorder");
        let after = titlebar_list(&c).expect("list");
        let order: Vec<&str> = after
            .iter()
            .filter(|n| n.parent_id.as_deref() == Some(group.id.as_str()))
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(order, vec![b.id.as_str(), a.id.as_str(), module.id.as_str()]);
        assert!(
            titlebar_reorder(&c, Some(&group.id), &ids[..1]).is_err(),
            "必须发完整的一层"
        );
    }

    /// 移除只动数据库：清掉关联、标题栏引用、模块归属和登记标记，记下移除
    /// 标记；插件开关和扩展自己的存储留着（重新添加后还在）。
    #[test]
    fn removal_only_touches_the_db_and_marks_the_extension() {
        let c = conn();
        linked_add(&c, "draw", "tool", r"C:\ext\draw").expect("link");
        linked_add(&c, "notes", "plugin", r"D:\notes").expect("link plugin");
        assert_eq!(
            linked_list(&c).expect("list"),
            vec![
                LinkedPackage {
                    extension_id: "draw".into(),
                    kind: "tool".into(),
                    root: r"C:\ext\draw".into(),
                },
                LinkedPackage {
                    extension_id: "notes".into(),
                    kind: "plugin".into(),
                    root: r"D:\notes".into(),
                },
            ]
        );
        assert!(linked_add(&c, "draw", "tool", r"C:\other").is_err(), "同 id 只能有一条");

        let module = module_add(&c, "tool", "绘图").expect("module");
        link_add(&c, "draw", "tool", &module.id).expect("member");
        db::set_meta(&c, "ext.links_seeded.draw", "1").expect("old meta");
        let group = titlebar_add(&c, None, "component", "扩展", "扩展").expect("component");
        titlebar_add(&c, Some(&group.id), "tool", "draw", "画板").expect("tool");
        set_plugin_enabled(&c, "notes", true).expect("switch");
        storage_set(&c, "notes", "draft", "x").expect("storage");

        forget_extension(&c, "draw").expect("remove");
        assert!(linked_list(&c).expect("list").iter().all(|l| l.extension_id != "draw"));
        assert!(module_ids_of(&c, "draw").expect("links").is_empty());
        assert!(titlebar_list(&c).expect("nodes").iter().all(|n| n.ref_id != "draw"));
        assert!(
            db::get_meta(&c, "ext.links_seeded.draw").expect("meta").is_none(),
            "重新关联时要按清单重新登记模块"
        );
        assert!(extension_removed(&c, "draw").expect("marked"), "扫描目录里的包也要隐藏");
        // 和 draw 无关的东西一点没动。
        assert!(plugin_enabled(&c, "notes", false).expect("switch"));
        assert_eq!(
            storage_get(&c, "notes", "draft").expect("storage"),
            Some("x".into())
        );
        // 重新添加同一个包就是明确的“要回来”。
        allow_extension(&c, "draw").expect("allow");
        assert!(!extension_removed(&c, "draw").expect("marked"));
    }

    fn module_names(c: &Connection, extension_id: &str) -> Vec<String> {
        let modules = module_list(c).expect("modules");
        module_ids_of(c, extension_id)
            .expect("module ids")
            .into_iter()
            .map(|id| {
                modules
                    .iter()
                    .find(|m| m.id == id)
                    .map(|m| m.name.clone())
                    .unwrap_or(id)
            })
            .collect()
    }

    #[test]
    fn builtins_are_per_kind_and_cannot_be_renamed() {
        let c = conn();
        let modules = module_list(&c).expect("modules");
        assert!(modules
            .iter()
            .any(|m| m.id == "builtin-mcp-tool" && m.kind == "tool" && m.built_in));
        assert!(modules
            .iter()
            .any(|m| m.id == "builtin-mcp-plugin" && m.kind == "plugin" && m.built_in));

        // 同一个名字可以在两套里各有一个。
        let tool = module_add(&c, "tool", "绘图").expect("tool module");
        let plugin = module_add(&c, "plugin", "绘图").expect("plugin module");
        assert_ne!(tool.id, plugin.id);
        assert!(module_add(&c, "tool", "绘图").is_err(), "同一套里不能重名");
        assert!(module_rename(&c, "builtin-mcp-tool", "别的").is_err());
    }

    #[test]
    fn renaming_a_module_keeps_members() {
        let c = conn();
        let module = module_add(&c, "tool", "绘图").expect("module");
        link_add(&c, "draw", "tool", &module.id).expect("member");
        link_add(&c, "draw", "tool", &module.id).expect("重复加算成功");
        assert_eq!(
            module_members(&c, &module.id).expect("members").len(),
            1,
            "重复加不会多出一条"
        );
        assert!(
            link_add(&c, "notes", "plugin", &module.id).is_err(),
            "工具模块不收插件"
        );

        let renamed = module_rename(&c, &module.id, "画图").expect("rename");
        assert_eq!(renamed.name, "画图");
        assert_eq!(module_members(&c, &module.id).expect("members"), vec!["draw"]);
        assert_eq!(module_ids_of(&c, "draw").expect("ids"), vec![module.id.clone()]);
    }

    #[test]
    fn every_package_lands_in_a_module_and_builtins_stay_fixed() {
        let c = conn();
        ensure_default_modules(&c).expect("defaults");
        assert_eq!(
            default_module_id(&c, "tool").expect("tool default"),
            DEFAULT_TOOL_MODULE_ID
        );
        assert_eq!(
            default_module_id(&c, "plugin").expect("plugin default"),
            DEFAULT_PLUGIN_MODULE_ID
        );

        // 没有归属的用户包落到「未分类」。
        ensure_user_package_module(&c, "draw", "tool").expect("default member");
        assert_eq!(
            module_names(&c, "draw"),
            vec![DEFAULT_TOOL_MODULE.to_string()]
        );

        // 进了真正的模块就离开「未分类」：面板里同一件工具不能既在模块里、
        // 又直接挂在分类下。
        let module = module_add(&c, "tool", "绘图").expect("module");
        link_add(&c, "draw", "tool", &module.id).expect("member");
        ensure_user_package_module(&c, "draw", "tool").expect("no-op");
        assert_eq!(module_names(&c, "draw"), vec!["绘图".to_string()]);

    }

    #[test]
    fn vendor_config_adds_renames_and_deletes_builtin_modules() {
        let c = conn();
        // 测试库预置了 MCP；先删掉，验证“有发布方配置时不自动建回来”。
        c.execute(
            "DELETE FROM extension_modules WHERE id = ?1",
            params![BUILTIN_TOOL_MODULE_ID],
        )
        .expect("reset tool module");
        ensure_default_modules_with(&c, false).expect("defaults");
        assert!(
            module_get(&c, BUILTIN_TOOL_MODULE_ID).expect("get").is_none(),
            "有发布方配置时，固定 MCP 模块不该被默认逻辑偷偷建回来"
        );

        let specs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(id, name)| (id.to_string(), name.to_string()))
                .collect()
        };

        let first = sync_builtin_modules(
            &c,
            "tool",
            &specs(&[("builtin-tool-mcp", "MCP"), ("builtin-tool-draw", "绘图")]),
        )
        .expect("sync");
        assert_eq!(first.len(), 2);
        assert_eq!(
            first.get("builtin-tool-draw"),
            Some(&"builtin-tool-draw".to_string())
        );
        let draw = module_get(&c, "builtin-tool-draw")
            .expect("get")
            .expect("row");
        assert_eq!(draw.name, "绘图");
        assert!(draw.built_in);
        link_add(&c, "kivai_draw", "tool", "builtin-tool-draw").expect("member");
        link_add(&c, "kivai_mcp_config", "tool", "builtin-tool-mcp").expect("member");
        // 另一类（插件）也有一份同样合法的配置；工具的增删不能波及它。
        sync_builtin_modules(
            &c,
            "plugin",
            &[("builtin-mcp-plugin".to_string(), "MCP".to_string())],
        )
        .expect("plugin sync");

        // 改名只改显示名，id 和成员关系都不动。
        sync_builtin_modules(
            &c,
            "tool",
            &specs(&[("builtin-tool-mcp", "MCP"), ("builtin-tool-draw", "画图")]),
        )
        .expect("rename");
        let draw = module_get(&c, "builtin-tool-draw")
            .expect("get")
            .expect("row");
        assert_eq!(draw.name, "画图");
        assert_eq!(
            module_ids_of(&c, "kivai_draw").expect("ids"),
            vec!["builtin-tool-draw".to_string()]
        );

        // 从配置里删掉 = 删模块 + 成员关系。用户模块和另一类不受影响。
        sync_builtin_modules(&c, "tool", &specs(&[("builtin-tool-draw", "画图")]))
            .expect("delete");
        assert!(module_get(&c, "builtin-tool-mcp").expect("get").is_none());
        assert!(module_ids_of(&c, "kivai_mcp_config").expect("ids").is_empty());
        assert!(module_get(&c, "builtin-tool-draw").expect("get").is_some());
        assert!(module_get(&c, BUILTIN_PLUGIN_MODULE_ID).expect("get").is_some());
    }

    #[test]
    fn vendor_config_adopts_a_same_named_user_module() {
        let c = conn();
        ensure_default_modules_with(&c, false).expect("defaults");
        let user = module_add(&c, "tool", "绘图").expect("user module");

        let actual = sync_builtin_modules(
            &c,
            "tool",
            &[("builtin-tool-draw".to_string(), "绘图".to_string())],
        )
        .expect("sync");
        assert_eq!(actual.get("builtin-tool-draw"), Some(&user.id));
        assert!(
            module_get(&c, "builtin-tool-draw").expect("get").is_none(),
            "同名模块已存在时沿用它的 id，不另建一条"
        );
        let adopted = module_get(&c, &user.id).expect("get").expect("row");
        assert!(adopted.built_in, "被发布方清单收编后就是只读模块");
        assert_eq!(adopted.name, "绘图");
    }

    #[test]
    fn vendor_config_adopts_a_legacy_named_builtin_module() {
        let c = conn();
        // 老版本按清单模块名建的行（内置、id 不是新配置的稳定 id）。
        let legacy = module_add(&c, "tool", "绘图").expect("module");
        c.execute(
            "UPDATE extension_modules SET built_in = 1 WHERE id = ?1",
            params![legacy.id],
        )
        .expect("mark builtin");

        let actual = sync_builtin_modules(
            &c,
            "tool",
            &[("builtin-tool-draw".to_string(), "绘图".to_string())],
        )
        .expect("sync");
        assert_eq!(actual.get("builtin-tool-draw"), Some(&legacy.id));
        assert!(
            module_get(&c, "builtin-tool-draw").expect("get").is_none(),
            "按名字接管老模块，不新建一条"
        );
        assert!(module_get(&c, &legacy.id).expect("get").is_some());
    }

    #[test]
    fn vendor_config_can_swap_or_reuse_module_names() {
        let c = conn();
        ensure_default_modules_with(&c, false).expect("defaults");
        sync_builtin_modules(
            &c,
            "tool",
            &[
                ("builtin-tool-a".to_string(), "A".to_string()),
                ("builtin-tool-b".to_string(), "B".to_string()),
            ],
        )
        .expect("seed");

        // 互换名字：id 不变，唯一索引不能中途撞上。
        sync_builtin_modules(
            &c,
            "tool",
            &[
                ("builtin-tool-a".to_string(), "B".to_string()),
                ("builtin-tool-b".to_string(), "A".to_string()),
            ],
        )
        .expect("swap");
        assert_eq!(
            module_get(&c, "builtin-tool-a").expect("get").expect("row").name,
            "B"
        );
        assert_eq!(
            module_get(&c, "builtin-tool-b").expect("get").expect("row").name,
            "A"
        );

        // B 从配置里删掉后，A 可以接管它刚让出来的名字。
        sync_builtin_modules(
            &c,
            "tool",
            &[("builtin-tool-a".to_string(), "A".to_string())],
        )
        .expect("reuse");
        assert!(module_get(&c, "builtin-tool-b").expect("get").is_none());
        assert_eq!(
            module_get(&c, "builtin-tool-a").expect("get").expect("row").name,
            "A"
        );
    }

    #[test]
    fn vendor_config_never_takes_over_the_default_bucket() {
        let c = conn();
        ensure_default_modules_with(&c, false).expect("defaults");

        let result = sync_builtin_modules(
            &c,
            "tool",
            &[(
                "builtin-tool-misc".to_string(),
                DEFAULT_TOOL_MODULE.to_string(),
            )],
        );
        assert!(result.is_err(), "默认「未分类」不能被收编为内置模块");
        let default = module_get(&c, DEFAULT_TOOL_MODULE_ID)
            .expect("get")
            .expect("row");
        assert!(!default.built_in);
        assert_eq!(default.name, DEFAULT_TOOL_MODULE);
    }

    #[test]
    fn vendor_config_rewrites_builtin_membership() {
        let c = conn();
        ensure_default_modules_with(&c, false).expect("defaults");
        sync_builtin_modules(
            &c,
            "tool",
            &[
                ("builtin-tool-a".to_string(), "A".to_string()),
                ("builtin-tool-b".to_string(), "B".to_string()),
            ],
        )
        .expect("sync");

        replace_builtin_module_memberships(
            &c,
            "kivai_x",
            "tool",
            &["builtin-tool-a".to_string()],
        )
        .expect("set");
        assert_eq!(
            module_ids_of(&c, "kivai_x").expect("ids"),
            vec!["builtin-tool-a".to_string()]
        );
        replace_builtin_module_memberships(
            &c,
            "kivai_x",
            "tool",
            &["builtin-tool-b".to_string()],
        )
        .expect("replace");
        assert_eq!(
            module_ids_of(&c, "kivai_x").expect("ids"),
            vec!["builtin-tool-b".to_string()]
        );

        let user = module_add(&c, "tool", "绘图").expect("user");
        assert!(
            replace_builtin_module_memberships(&c, "kivai_x", "tool", &[user.id]).is_err(),
            "内置包不能放进用户模块"
        );
        assert!(
            replace_builtin_module_memberships(
                &c,
                "kivai_x",
                "plugin",
                &["builtin-tool-b".to_string()]
            )
            .is_err(),
            "插件包不能放进工具模块"
        );
    }

    #[test]
    fn old_module_names_are_migrated_but_user_renames_are_kept() {
        let c = conn();
        // 模拟老库：内置模块和默认模块都还是旧名字。
        for (id, legacy) in [
            (BUILTIN_TOOL_MODULE_ID, "MCP工具"),
            (BUILTIN_PLUGIN_MODULE_ID, "MCP插件"),
            (DEFAULT_TOOL_MODULE_ID, "自定义工具"),
            (DEFAULT_PLUGIN_MODULE_ID, "自定义插件"),
        ] {
            c.execute(
                "UPDATE extension_modules SET name = ?1 WHERE id = ?2",
                params![legacy, id],
            )
            .expect("旧名字");
        }

        ensure_default_modules(&c).expect("migrate");
        let name_of = |id: &str| -> String {
            c.query_row(
                "SELECT name FROM extension_modules WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("module")
        };
        assert_eq!(name_of(BUILTIN_TOOL_MODULE_ID), BUILTIN_TOOL_MODULE);
        assert_eq!(name_of(BUILTIN_PLUGIN_MODULE_ID), BUILTIN_PLUGIN_MODULE);
        assert_eq!(name_of(DEFAULT_TOOL_MODULE_ID), DEFAULT_TOOL_MODULE);
        assert_eq!(name_of(DEFAULT_PLUGIN_MODULE_ID), DEFAULT_PLUGIN_MODULE);

        // 上一版把默认模块叫「扩展工具/扩展插件」，也要迁到「未分类」。
        c.execute(
            "UPDATE extension_modules SET name = '扩展工具' WHERE id = ?1",
            params![DEFAULT_TOOL_MODULE_ID],
        )
        .expect("上一版名字");
        ensure_default_modules(&c).expect("migrate again");
        assert_eq!(name_of(DEFAULT_TOOL_MODULE_ID), DEFAULT_TOOL_MODULE);

        // 用户给默认模块改过名，就不该被迁移逻辑覆盖。
        module_rename(&c, DEFAULT_TOOL_MODULE_ID, "我的工具").expect("rename");
        ensure_default_modules(&c).expect("again");
        assert_eq!(name_of(DEFAULT_TOOL_MODULE_ID), "我的工具");
    }

    #[test]
    fn old_memberships_that_break_the_fixed_rules_are_repaired() {
        let c = conn();
        let custom = module_add(&c, "tool", "绘图").expect("custom");

        // 用户包旧数据里被放进了内置模块；加载时清掉，保留合法的自建模块。
        link_add(&c, "draw", "tool", BUILTIN_TOOL_MODULE_ID).expect("old builtin");
        link_add(&c, "draw", "tool", &custom.id).expect("custom");
        ensure_user_package_module(&c, "draw", "tool").expect("repair user");
        let ids = module_ids_of(&c, "draw").expect("ids");
        assert!(!ids.iter().any(|id| id == BUILTIN_TOOL_MODULE_ID));
        assert!(ids.contains(&custom.id));

        // 内置包旧数据里被移进了自建模块；加载时按发布方清单收回只读模块。
        link_add(&c, "kivai_mcp_config", "tool", &custom.id).expect("old move");
        replace_builtin_module_memberships(
            &c,
            "kivai_mcp_config",
            "tool",
            &[BUILTIN_TOOL_MODULE_ID.to_string()],
        )
        .expect("repair builtin");
        assert_eq!(
            module_ids_of(&c, "kivai_mcp_config").expect("ids"),
            vec![BUILTIN_TOOL_MODULE_ID.to_string()]
        );
    }

    #[test]
    fn dragging_between_modules_moves_only_that_membership() {
        let c = conn();
        let from = module_add(&c, "tool", "绘图").expect("from");
        let to = module_add(&c, "tool", "工具").expect("to");
        let keep = module_add(&c, "tool", "保留").expect("keep");
        link_add(&c, "draw", "tool", &from.id).expect("from member");
        link_add(&c, "draw", "tool", &keep.id).expect("keep member");

        let target = link_move(&c, "draw", "tool", &from.id, &to.id).expect("move");
        assert_eq!(target.id, to.id);
        let ids = module_ids_of(&c, "draw").expect("ids");
        assert!(ids.contains(&to.id));
        assert!(ids.contains(&keep.id));
        assert!(!ids.contains(&from.id));
        assert!(module_members(&c, &from.id).expect("members").is_empty());

        // 目标模块类型不对就整个拒绝，来源不动。
        let plugin = module_add(&c, "plugin", "笔记").expect("plugin module");
        assert!(link_move(&c, "draw", "tool", &to.id, &plugin.id).is_err());
        assert!(module_ids_of(&c, "draw").expect("ids").contains(&to.id));
    }

    /// 标题栏模块是扩展面板模块的一份快照：两边各自改名，互不回写。
    #[test]
    fn titlebar_module_snapshot_and_panel_module_are_independent() {
        let c = conn();
        let module = module_add(&c, "tool", "绘图").expect("module");
        link_add(&c, "draw", "tool", &module.id).expect("member");

        let group = titlebar_add(&c, None, "component", "扩展", "扩展").expect("component");
        let bar_module =
            titlebar_add(&c, Some(&group.id), "module", &module.id, "绘图").expect("module node");
        let tool = titlebar_add(&c, Some(&bar_module.id), "tool", "draw", "画板")
            .expect("snapshot tool");

        // 扩展面板改名：标题栏快照的模块名、引用和下面的工具都不变。
        module_rename(&c, &module.id, "画图").expect("panel rename");
        let after = titlebar_node(&c, &bar_module.id)
            .expect("get")
            .expect("still there");
        assert_eq!(after.label, "绘图");
        assert_eq!(after.ref_id, module.id);
        assert!(titlebar_node(&c, &tool.id).expect("get").is_some());

        // 标题栏改名：扩展面板的模块名不变。
        titlebar_rename(&c, &bar_module.id, "我的绘图").expect("titlebar rename");
        assert_eq!(
            module_get(&c, &module.id).expect("get").expect("module").name,
            "画图"
        );
        assert!(titlebar_node(&c, &tool.id).expect("get").is_some());
    }

    /// 工具的名字和图标跟扩展包走，标题栏里只能改组件/模块名。
    #[test]
    fn titlebar_tool_nodes_cannot_be_renamed() {
        let c = conn();
        let tool = titlebar_add(&c, None, "tool", "draw", "画板").expect("tool node");
        let err = titlebar_rename(&c, &tool.id, "别的名字").expect_err("tool rename");
        assert!(err.to_string().contains("扩展包"), "err: {err}");
        let after = titlebar_node(&c, &tool.id).expect("get").expect("still there");
        assert_eq!(after.label, "画板");

        // 组件和模块照旧可以改名。
        let group = titlebar_add(&c, None, "component", "扩展", "扩展").expect("component");
        titlebar_rename(&c, &group.id, "我的扩展").expect("component rename");
    }

    #[test]
    fn legacy_named_links_migrate_to_typed_modules() {
        let c = conn();
        c.execute(
            "INSERT INTO extension_links (extension_id, module, created_at)
             VALUES ('notes', '笔记', 1)",
            [],
        )
        .expect("legacy link");
        migrate_legacy_links(&c, "notes", "plugin").expect("migrate");
        let modules = module_list(&c).expect("modules");
        let notes = modules
            .iter()
            .find(|m| m.kind == "plugin" && m.name == "笔记")
            .expect("migrated module");
        assert_eq!(module_members(&c, &notes.id).expect("members"), vec!["notes"]);
        let old: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM extension_links WHERE extension_id = 'notes'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(old, 0, "迁移完就删掉老行");
        // 再迁一次不会多出成员。
        migrate_legacy_links(&c, "notes", "plugin").expect("migrate again");
        assert_eq!(module_members(&c, &notes.id).expect("members").len(), 1);
    }

    /// 二级顺序：面板存下的顺序优先，新出现的条目补在末尾。
    #[test]
    fn level2_order_keeps_saved_order_and_appends_new_entries() {
        let c = conn();
        ensure_default_modules(&c).expect("defaults");
        module_add(&c, "tool", "绘图").expect("module");
        ensure_user_package_module(&c, "draw", "tool").expect("root");
        ensure_user_package_module(&c, "notes", "tool").expect("root 2");

        let natural = level2_order(&c, "tool").expect("natural");
        assert_eq!(natural.len(), 3, "一个模块 + 两个直接放的扩展");
        // 全部条目倒着存：读回来就是这条顺序，不会漏也不会重复。
        let mut reversed = natural.clone();
        reversed.reverse();
        level2_save(&c, "tool", &reversed).expect("save");
        assert_eq!(level2_order(&c, "tool").expect("order"), reversed);

        // 新模块没记录，自动补在末尾，不会把已排的顺序冲掉。
        let extra = module_add(&c, "tool", "新模块").expect("extra");
        let after = level2_order(&c, "tool").expect("order");
        assert_eq!(after.len(), 4);
        assert_eq!(after[..3], reversed[..]);
        assert_eq!(after[3].id, extra.id);
        assert_eq!(after[3].entry_kind, "module");

        // 保存时混进不存在的 token 会被丢掉，不会污染顺序。
        let mut bogus = level2_order(&c, "tool").expect("order");
        bogus.push(Level2Entry {
            entry_kind: "module".into(),
            id: "no-such".into(),
        });
        level2_save(&c, "tool", &bogus).expect("save");
        assert_eq!(level2_order(&c, "tool").expect("order").len(), 4);
    }

    /// 拖到分类下：离开所有模块，插到二级顺序的指定位置；再进模块也互斥。
    #[test]
    fn link_to_root_takes_extension_out_of_modules_and_inserts_at_index() {
        let c = conn();
        ensure_default_modules(&c).expect("defaults");
        let module = module_add(&c, "tool", "绘图").expect("module");
        link_add(&c, "draw", "tool", &module.id).expect("member");
        ensure_user_package_module(&c, "notes", "tool").expect("root");

        link_to_root(&c, "draw", "tool", Some(0)).expect("to root");
        assert_eq!(
            module_ids_of(&c, "draw").expect("ids"),
            vec![DEFAULT_TOOL_MODULE_ID.to_string()],
            "到分类下就离开所有模块"
        );
        let order = level2_order(&c, "tool").expect("order");
        assert_eq!(order[0].entry_kind, "extension");
        assert_eq!(order[0].id, "draw");
        assert_eq!(
            order.iter().filter(|e| e.id == "draw").count(),
            1,
            "同一条目只出现一次"
        );

        // 再拖进真模块：同样互斥，只留在模块里。
        link_add(&c, "draw", "tool", &module.id).expect("member");
        assert_eq!(
            module_ids_of(&c, "draw").expect("ids"),
            vec![module.id.clone()]
        );
        assert!(
            level2_order(&c, "tool")
                .expect("order")
                .iter()
                .all(|e| !(e.entry_kind == "extension" && e.id == "draw")),
            "进了模块就不再是二级条目"
        );
    }

    /// 内置模块的顺序按给定下标重写；用户模块一个都不许动。
    #[test]
    fn builtin_order_is_written_by_index_and_never_touches_user_modules() {
        let c = conn();
        let user = module_add(&c, "tool", "绘图").expect("user");
        c.execute(
            "INSERT INTO extension_modules (id, kind, name, built_in, created_at)
             VALUES ('builtin-tool-cli', 'tool', '基础', 1, 50)",
            [],
        )
        .expect("cli");
        c.execute(
            "UPDATE extension_modules SET sort_order = 7 WHERE id = ?1",
            params![user.id],
        )
        .expect("用户模块先占一个非零顺序");

        set_builtin_module_order_in(
            &c,
            "tool",
            &["builtin-tool-cli".to_string(), BUILTIN_TOOL_MODULE_ID.to_string()],
        )
        .expect("order");

        let order = |id: &str| -> i64 {
            c.query_row(
                "SELECT sort_order FROM extension_modules WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("row")
        };
        assert_eq!(order("builtin-tool-cli"), 0);
        assert_eq!(order(BUILTIN_TOOL_MODULE_ID), 1);
        assert_eq!(order(&user.id), 7, "用户模块的顺序不该被清单挤掉");

        // 面板按 kind 分区画，所以只有同 kind 里的相对位置有意义。插件那边也有
        // 一个 sort_order = 0 的内置模块，混在一起比会把两条线搅乱。
        let tools: Vec<String> = module_list(&c)
            .expect("list")
            .into_iter()
            .filter(|m| m.kind == "tool")
            .map(|m| m.id)
            .collect();
        assert_eq!(tools[0], "builtin-tool-cli", "清单里的 0 号排最前");
        assert_eq!(tools[1], BUILTIN_TOOL_MODULE_ID);
        let at = |id: &String| tools.iter().position(|t| t == id).expect("user module");
        assert!(
            at(&user.id) > at(&BUILTIN_TOOL_MODULE_ID.to_string()),
            "用户模块排在所有内置模块后面"
        );
    }

    /// 标题栏快照改名只认：模块节点、这个 id、这个旧名。别的快照一概不动。
    #[test]
    fn titlebar_label_migration_matches_only_the_old_snapshot() {
        let c = conn();
        ensure_default_modules(&c).expect("defaults");
        let module = module_add(&c, "tool", "基础").expect("module");
        let cli = titlebar_add(&c, None, "module", &module.id, "CLI").expect("snapshot");
        let group = titlebar_add(&c, None, "component", "group", "分组").expect("component");
        let other = titlebar_add(&c, Some(&group.id), "module", BUILTIN_TOOL_MODULE_ID, "CLI")
            .expect("别的模块也叫 CLI");
        let kept = titlebar_add(&c, None, "module", &module.id, "我的基础").expect("kept");

        let changed = rename_titlebar_labels_in(&c, &module.id, "CLI", "基础").expect("rename");
        assert_eq!(changed, 1);

        let label = |id: &str| -> String {
            c.query_row(
                "SELECT label FROM extension_titlebar WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("node")
        };
        assert_eq!(label(&cli.id), "基础");
        assert_eq!(label(&other.id), "CLI", "别的模块的快照不跟着改");
        assert_eq!(label(&kept.id), "我的基础", "用户自己改过的名字不动");
    }

    #[test]
    fn the_locked_mcp_module_is_created_once_and_cannot_be_edited() {
        let c = conn();
        let first = ensure_locked_mcp_module(&c).expect("ensure");
        assert_eq!(first.name, LOCKED_MCP_MODULE_NAME);
        assert!(first.locked);
        assert!(!first.built_in);

        let second = ensure_locked_mcp_module(&c).expect("ensure again");
        assert_eq!(second.id, first.id, "重复加载不能建出第二个");

        assert!(module_rename(&c, &first.id, "改名").is_err(), "锁定模块不能改名");
        assert!(module_delete(&c, &first.id).is_err(), "锁定模块不能删除");
        assert!(module_is_locked(&c, &first.id).expect("locked"));

        // 用户手动加包被拒；安装流程用的 pin 可以。
        assert!(link_add(&c, "notes", "plugin", &first.id).is_err());
        pin_mcp_package(&c, "notes").expect("pin");
        assert_eq!(module_members(&c, &first.id).expect("members"), vec!["notes"]);
        unpin_mcp_package(&c, "notes").expect("unpin");
        assert!(module_members(&c, &first.id).expect("members").is_empty());
    }

    #[test]
    fn a_pinned_plugin_cannot_be_hung_elsewhere_or_dropped_at_root() {
        let c = conn();
        ensure_default_modules(&c).expect("defaults");
        let locked = ensure_locked_mcp_module(&c).expect("locked");
        let other = module_add(&c, "plugin", "我的工具").expect("module");
        pin_mcp_package(&c, "wechat_send").expect("pin");

        assert!(link_add(&c, "wechat_send", "plugin", &other.id).is_err());
        assert!(link_to_root(&c, "wechat_send", "plugin", None).is_err());
        assert_eq!(
            module_members(&c, &locked.id).expect("members"),
            vec!["wechat_send"],
            "被拒的移动不能改动归属"
        );

        // 没被钉住的插件不受影响。
        link_to_root(&c, "notes", "plugin", None).expect("普通插件可以放到分类下");
    }

    #[test]
    fn an_existing_user_module_with_the_same_name_is_adopted_not_duplicated() {
        let c = conn();
        ensure_default_modules(&c).expect("defaults");
        let user = module_add(&c, "plugin", LOCKED_MCP_MODULE_NAME).expect("user module");
        let locked = ensure_locked_mcp_module(&c).expect("ensure");
        assert_eq!(locked.id, user.id, "同名用户模块直接沿用");
        assert!(locked.locked);
        assert!(module_is_locked(&c, &user.id).expect("locked"));
    }

    #[test]
    fn mcp_approvals_round_trip_and_drop_with_the_obsolete_extension() {
        let c = conn();
        assert!(mcp_approval_get(&c, "wechat_send").expect("get").is_none());
        mcp_approval_set(&c, "wechat_send", "hash-a", "/pkg").expect("set");
        assert_eq!(
            mcp_approval_get(&c, "wechat_send").expect("get"),
            Some(McpApproval {
                command_hash: "hash-a".into(),
                package_root: "/pkg".into(),
            })
        );
        // 同 id 覆盖（命令或目录变了）。
        mcp_approval_set(&c, "wechat_send", "hash-b", "/other").expect("overwrite");
        assert_eq!(
            mcp_approval_get(&c, "wechat_send").expect("get"),
            Some(McpApproval {
                command_hash: "hash-b".into(),
                package_root: "/other".into(),
            })
        );

        // 废弃内置 id 的库内残留（开关、成员、确认）一次清掉。
        let locked = ensure_locked_mcp_module(&c).expect("locked");
        pin_mcp_package(&c, "kivai_mcp").expect("pin");
        set_plugin_enabled(&c, "kivai_mcp", true).expect("switch");
        mcp_approval_set(&c, "kivai_mcp", "old", "/old").expect("approve");
        drop_obsolete_extension(&c, "kivai_mcp").expect("drop");
        assert!(!plugin_enabled(&c, "kivai_mcp", false).expect("switch"));
        assert!(mcp_approval_get(&c, "kivai_mcp").expect("get").is_none());
        assert!(module_members(&c, &locked.id).expect("members").is_empty());

        mcp_approval_clear(&c, "wechat_send").expect("clear");
        assert!(mcp_approval_get(&c, "wechat_send").expect("get").is_none());
    }
}
