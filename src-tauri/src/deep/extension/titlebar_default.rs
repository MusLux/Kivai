//! 随安装包发布的默认标题栏（`builtin-titlebar.json`）。
//!
//! 两个入口共用这一份文件和 [`seed`]：
//!
//! - **全新安装**（库里还没有 `kivai.db`）时自动播种一次；
//! - 「管理组件」窗口里的「恢复默认」按钮（`restore_default_titlebar`）。
//!
//! 版本更新、覆盖安装、卸载重装都不会自动重置标题栏——用户现有的布局原样保留，
//! 想回到默认只能走「恢复默认」。
//!
//! 播下去的是普通标题栏引用（组件/模块/工具），不沾 `built_in`：之后用户在
//! 「管理组件」里改名、增删、拖动排序，和手动加进来的节点完全一样。
//!
//! 文件缺失或写坏时整段跳过（标题栏保持原样，首次安装就是空的），不拦启动。

use super::store;
use crate::error::Result;
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

/// 安装目录里的文件名（仓库里叫 `builtin/titlebar.json`）。
pub const FILE_NAME: &str = "builtin-titlebar.json";
const SCHEMA: u32 = 1;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    schema: u32,
    /// 标题栏的根节点。树是一层层挂下去的，最深三层。
    nodes: Vec<RawNode>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNode {
    kind: String,
    /// 模块写内置模块 id，工具写扩展包 id；组件不用写（播种时自己生成）。
    #[serde(default, rename = "ref")]
    ref_id: String,
    label: String,
    #[serde(default)]
    children: Vec<RawNode>,
}

/// 一条通过校验的默认节点。形状和 `RawNode` 一样，但字符串都去过空白。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: String,
    pub ref_id: String,
    pub label: String,
    pub children: Vec<Node>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitlebarDefaults {
    nodes: Vec<Node>,
}

/// 安装目录里的配置。缺失、超限或解析失败都返回 `None`（调用方直接跳过）。
pub fn load(install_dir: Option<&Path>) -> Option<TitlebarDefaults> {
    let path = install_dir?.join(FILE_NAME);
    let size = std::fs::metadata(&path).ok()?.len();
    if size > MAX_CONFIG_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    parse(&bytes).ok()
}

/// 解析并校验整份配置。错误是给人看的说明（只在测试/诊断里用到）。
pub fn parse(bytes: &[u8]) -> std::result::Result<TitlebarDefaults, String> {
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!("默认标题栏配置超过 {MAX_CONFIG_BYTES} 字节。"));
    }
    // Windows 记事本可能存成带 BOM 的 UTF-8；JSON 本身不认 BOM，这里吞掉。
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let raw: RawConfig = serde_json::from_slice(bytes)
        .map_err(|e| format!("默认标题栏配置不是合法 JSON，或字段名/类型不对：{e}"))?;
    if raw.schema != SCHEMA {
        return Err(format!("默认标题栏配置 schema 必须是 {SCHEMA}。"));
    }
    if count_nodes(&raw.nodes) > store::MAX_TITLEBAR_NODES {
        return Err(format!(
            "默认标题栏最多 {} 个节点。",
            store::MAX_TITLEBAR_NODES
        ));
    }
    Ok(TitlebarDefaults {
        nodes: validate_level("nodes", raw.nodes, None)?,
    })
}

fn count_nodes(nodes: &[RawNode]) -> usize {
    nodes
        .iter()
        .map(|node| 1 + count_nodes(&node.children))
        .sum()
}

/// 逐层校验。规则和 `store::titlebar_add` 保持一套：
/// 组件只能在根上；模块在根或组件下；工具在根、组件或模块下。
fn validate_level(
    path: &str,
    raw: Vec<RawNode>,
    parent_kind: Option<&str>,
) -> std::result::Result<Vec<Node>, String> {
    let mut labels = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (index, node) in raw.into_iter().enumerate() {
        let at = format!("{path}[{index}]");
        let kind = node.kind.trim();
        let allowed = match (kind, parent_kind) {
            ("component", None) => true,
            ("module", None | Some("component")) => true,
            ("tool", None | Some("component") | Some("module")) => true,
            _ => false,
        };
        if !allowed {
            return Err(format!(
                "{at} 不能是「{kind}」{}。",
                match parent_kind {
                    Some(parent) => format!("，也不能挂在「{parent}」下面"),
                    None => String::new(),
                }
            ));
        }

        let label = node.label.trim();
        if label.is_empty() || label.chars().count() > store::MAX_TITLEBAR_LABEL {
            return Err(format!(
                "{at}.label 必须为 1–{} 个字符。",
                store::MAX_TITLEBAR_LABEL
            ));
        }
        if label.chars().any(char::is_control) {
            return Err(format!("{at}.label 不能包含控制字符。"));
        }

        let ref_id = node.ref_id.trim();
        if kind != "component" && ref_id.is_empty() {
            return Err(format!("{at}.ref 不能为空。"));
        }
        if kind == "module" && ref_id.chars().count() > store::MAX_MODULE_CHARS {
            return Err(format!(
                "{at}.ref 最长 {} 个字符。",
                store::MAX_MODULE_CHARS
            ));
        }

        // 同一层里重名的组件/模块没有意义；工具允许重复（同一个工具可以出现在
        // 两个模块里），和 `titlebar_add` 的判据一致。
        if kind != "tool" && !labels.insert(label.to_string()) {
            return Err(format!("{at}.label「{label}」和同层的组件/模块重名了。"));
        }

        let children = validate_level(&format!("{at}.children"), node.children, Some(kind))?;
        out.push(Node {
            kind: kind.to_string(),
            ref_id: ref_id.to_string(),
            label: label.to_string(),
            children,
        });
    }
    Ok(out)
}

/// 把默认标题栏播进库：先清空现有节点，再按文件顺序一层层加。
///
/// 调用方已经按「新安装 / 卸载后重装」把过一遍，这里不再判断。
/// 用事务包住：文件写到一半坏了也不会留下半棵树。
pub fn seed(conn: &Connection, defaults: &TitlebarDefaults) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM extension_titlebar", [])?;
    for node in &defaults.nodes {
        insert(&tx, None, node)?;
    }
    tx.commit()?;
    Ok(())
}

fn insert(conn: &Connection, parent_id: Option<&str>, node: &Node) -> Result<()> {
    // 组件的 `ref_id` 由 `titlebar_add` 自己生成（组件不引用扩展包），
    // 但那个函数要求传进来的引用非空；给名字即可，落库前会被替换掉。
    let ref_id = if node.kind == "component" {
        &node.label
    } else {
        &node.ref_id
    };
    let added = store::titlebar_add(conn, parent_id, &node.kind, ref_id, &node.label)?;
    for child in &node.children {
        insert(conn, Some(&added.id), child)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(crate::db::SCHEMA).expect("schema");
        conn
    }

    fn shipped() -> TitlebarDefaults {
        parse(include_bytes!("../../../builtin/titlebar.json")).expect("随包默认标题栏")
    }

    #[test]
    fn the_shipped_default_is_the_current_layout() {
        let defaults = shipped();
        let roots = &defaults.nodes;
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].kind, "component");
        assert_eq!(roots[0].label, "工具");

        let children = &roots[0].children;
        assert_eq!(children.len(), 2);
        let module = &children[0];
        assert_eq!(module.kind, "module");
        assert_eq!(module.ref_id, "builtin-tool-general");
        assert_eq!(module.label, "通用");
        assert_eq!(
            module
                .children
                .iter()
                .map(|node| (node.ref_id.as_str(), node.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("kivai_appearance", "主题"),
                ("kivai_browser", "浏览器"),
                ("kivai_terminal", "终端"),
            ]
        );
        assert_eq!(children[1].kind, "tool");
        assert_eq!(children[1].ref_id, "kivai_mcp_config");
        assert_eq!(children[1].label, "MCP 配置");
    }

    #[test]
    fn seed_replaces_whatever_was_there_and_keeps_order() {
        let c = conn();
        store::titlebar_add(&c, None, "component", "g", "旧组件").expect("old node");
        store::titlebar_add(&c, None, "tool", "old_tool", "旧工具").expect("old tool");

        seed(&c, &shipped()).expect("seed");

        let nodes = store::titlebar_list(&c).expect("list");
        assert_eq!(nodes.len(), 6, "旧节点应被清掉：{nodes:?}");

        let root = nodes
            .iter()
            .find(|node| node.parent_id.is_none())
            .expect("root component");
        assert_eq!((root.kind.as_str(), root.label.as_str()), ("component", "工具"));

        let module = nodes
            .iter()
            .find(|node| node.parent_id.as_deref() == Some(root.id.as_str()))
            .expect("module under component");
        assert_eq!(
            (module.kind.as_str(), module.ref_id.as_str(), module.sort),
            ("module", "builtin-tool-general", 0)
        );

        let mut tools: Vec<_> = nodes
            .iter()
            .filter(|node| node.parent_id.as_deref() == Some(module.id.as_str()))
            .collect();
        tools.sort_by_key(|node| node.sort);
        assert_eq!(
            tools
                .iter()
                .map(|node| (node.ref_id.as_str(), node.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("kivai_appearance", "主题"),
                ("kivai_browser", "浏览器"),
                ("kivai_terminal", "终端"),
            ]
        );

        let mcp = nodes
            .iter()
            .find(|node| node.kind == "tool" && node.ref_id == "kivai_mcp_config")
            .expect("mcp config tool");
        assert_eq!(mcp.parent_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(mcp.sort, 1);
    }

    #[test]
    fn bad_shapes_are_rejected_up_front() {
        let cases = [
            (
                r#"{"schema":1,"nodes":[{"kind":"module","ref":"m","label":"模块","children":[{"kind":"module","ref":"m2","label":"模块二"}]}]}"#,
                "模块不能套模块",
            ),
            (
                r#"{"schema":1,"nodes":[{"kind":"component","label":"甲","children":[{"kind":"component","label":"乙"}]}]}"#,
                "组件不能套组件",
            ),
            (
                r#"{"schema":1,"nodes":[{"kind":"tool","ref":"t","label":"工具","children":[{"kind":"tool","ref":"t2","label":"工具二"}]}]}"#,
                "工具下面不能再挂节点",
            ),
            (
                r#"{"schema":1,"nodes":[{"kind":"component","label":"甲"},{"kind":"component","label":"甲"}]}"#,
                "同层组件/模块重名",
            ),
            (
                r#"{"schema":1,"nodes":[{"kind":"tool","label":"工具"}]}"#,
                "工具缺 ref",
            ),
            (
                r#"{"schema":1,"nodes":[{"kind":"wat","ref":"x","label":"怪"}]}"#,
                "未知 kind",
            ),
        ];
        for (json, why) in cases {
            assert!(parse(json.as_bytes()).is_err(), "{why} 应被拒绝");
        }
    }
}
