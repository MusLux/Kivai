//! 子 Agent 定义：全局配置 + 项目应用。
//!
//! 这里只管**配置**：叫什么、干什么、用哪个模型、能碰哪些工具、权限天花板、
//! 应用到哪些项目。运行时的快照、并发、取消和结果契约在 `run` 里。
//!
//! ## 为什么定义不再属于项目
//!
//! 子 Agent 是独立定义，和项目通过 `subagent_projects` 多对多关联（2026-11-14
//! 改）。删项目只解除应用，定义还在；删定义只删关联，项目不动。项目目录仍然
//! 是它的工作目录，但工作目录取自**调用方会话**所在的项目——同一个「代码审查」
//! 在 A、B 两个项目里各看到各自的项目目录，定义本身不存路径。
//!
//! ## 规则只在这里判一次
//!
//! 名称非空且**全局唯一**、权限天花板是已知档位、接入点和模型要么都有要么都没有、
//! 禁止项不可分配、新增的关联项目必须存在且在建。运行期还会再收窄一次（当前轮
//! 可用 ∩ 这里的 allowlist − 禁止项），但那是第二道，不是替代。

use crate::db;
use crate::deep::project;
use crate::domain::{Subagent, SubagentDraft};
use crate::error::{fail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// 新建议子 Agent 的默认工具集：只读、联网、技能查询。
///
/// 写文件、跑命令、UI 动作默认都不给——它们要么动用户的东西，要么需要确认，
/// 而子代理没有确认框（完全权限下会直接放行，但默认不把写权限交出去）。
/// 用户真需要时在界面上逐个勾。
pub const DEFAULT_TOOLS: &[&str] = &[
    "kivai_read_file",
    "kivai_list_dir",
    "kivai_search_files",
    "kivai_grep",
    "kivai_read_image",
    "kivai_ocr_image",
    "kivai_web_search",
    "kivai_web_fetch",
    "kivai_skill",
];

/// 不可分配给子 Agent 的工具。
///
/// 分三类，理由都一样：子代理是**无人值守**的，这些工具要么能递归、要么能
/// 改宿主的工具加载状态、要么会碰用户的屏幕/终端，而子代理没有确认框。
///
/// - 递归/编排：`spawn_subagent`、`list_subagents`（Phase 1 才有，先占位）；
/// - 宿主状态：`kivai_output`（产出归父轮）、`kivai_load`（不能绕过 allowlist 扩组）、
///   `kivai_mcp` / `kivai_mcp_config`（管理配置）；
/// - 用户桌面：浏览器、页面、截图、UI 动作、启动应用、终端；
/// - 深度记忆：`kivai_memory_search` 故意不给——子 Agent 跑在后台、无人值守，
///   记忆检索是主轮结合当前对话决定要不要做的事；`restricted_to` 清空 memory
///   槽位是第二道锁；
/// - 无关项：外观、语音。
pub const BLOCKED_TOOLS: &[&str] = &[
    "spawn_subagent",
    "list_subagents",
    "kivai_output",
    "kivai_load",
    "kivai_mcp",
    "kivai_mcp_config",
    "kivai_memory_search",
    "kivai_browser",
    "kivai_read_page",
    "kivai_screenshot",
    "kivai_ui_act",
    "kivai_ui_controls",
    "kivai_ui_wait",
    "kivai_ui_windows",
    "kivai_launch_app",
    "kivai_open",
    "kivai_terminal",
    "kivai_shell",
    "kivai_probe_terminal",
    "kivai_appearance",
    "kivai_voice_sensevoice",
    "kivai_draw",
];

/// 界面上的工具分组。只列内置工具；扩展/MCP 工具由运行时按当前项目解析，
/// 不在这里硬编码。`blocked` 的分组在界面上只读、不可勾选。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolChoice {
    pub name: String,
    pub label: String,
    pub blocked: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolGroupChoice {
    pub id: String,
    pub label: String,
    pub tools: Vec<ToolChoice>,
}

/// 给界面用的整份工具目录：分组 + 新建时的默认勾选。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolCatalog {
    pub groups: Vec<ToolGroupChoice>,
    pub default_tools: Vec<String>,
}

/// 给界面用的工具目录。
pub fn tool_catalog() -> ToolCatalog {
    fn group(id: &str, label: &str, tools: &[(&str, &str)]) -> ToolGroupChoice {
        ToolGroupChoice {
            id: id.into(),
            label: label.into(),
            tools: tools
                .iter()
                .map(|(name, label)| ToolChoice {
                    name: (*name).into(),
                    label: (*label).into(),
                    blocked: BLOCKED_TOOLS.contains(name),
                })
                .collect(),
        }
    }

    ToolCatalog {
        groups: vec![
        group(
            "file",
            "文件",
            &[
                ("kivai_read_file", "读文件"),
                ("kivai_write_file", "写文件"),
                ("kivai_edit_file", "精确替换"),
                ("kivai_delete_file", "删除文件"),
                ("kivai_list_dir", "列目录"),
                ("kivai_search_files", "搜文件"),
                ("kivai_grep", "搜内容"),
                ("kivai_read_image", "读图片"),
                ("kivai_ocr_image", "识别图中文字"),
            ],
        ),
        group(
            "command",
            "命令",
            &[
                ("kivai_run_command", "运行命令"),
                ("kivai_shell", "终端命令"),
                ("kivai_terminal", "终端会话"),
                ("kivai_probe_terminal", "探测终端"),
            ],
        ),
        group(
            "desktop",
            "桌面",
            &[
                ("kivai_launch_app", "启动应用"),
                ("kivai_open", "打开文件/链接"),
                ("kivai_screenshot", "截图"),
                ("kivai_ui_act", "UI 操作"),
                ("kivai_ui_controls", "列控件"),
                ("kivai_ui_wait", "等待窗口"),
                ("kivai_ui_windows", "列窗口"),
            ],
        ),
        group(
            "browser",
            "浏览器",
            &[
                ("kivai_browser", "浏览器操作"),
                ("kivai_read_page", "读当前页面"),
            ],
        ),
        group(
            "web",
            "联网",
            &[
                ("kivai_web_search", "网页搜索"),
                ("kivai_web_fetch", "抓取网页"),
            ],
        ),
        group(
            "media",
            "图像与视频",
            &[
                ("kivai_draw", "绘图"),
                ("kivai_generate_image", "生成图像"),
                ("kivai_generate_video", "生成视频"),
                ("kivai_generate_speech", "生成配音"),
            ],
        ),
        group(
            "host",
            "宿主与编排",
            &[
                ("kivai_output", "登记产出"),
                ("kivai_skill", "查技能"),
                ("kivai_load", "加载工具组"),
                ("kivai_mcp", "MCP 工具"),
                ("kivai_mcp_config", "MCP 配置"),
                ("kivai_appearance", "外观"),
                ("kivai_voice_sensevoice", "语音识别"),
            ],
        ),
        ],
        default_tools: DEFAULT_TOOLS.iter().map(|s| (*s).to_string()).collect(),
    }
}

pub(super) fn clean_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return fail("子 Agent 要有名字。");
    }
    if name.chars().count() > 40 {
        return fail("名字太长了，40 个字以内。");
    }
    if name.chars().any(|c| c.is_control()) {
        return fail("名字里不能有控制字符。");
    }
    Ok(name.to_string())
}

pub(super) fn clean_purpose(raw: &str) -> Result<String> {
    let purpose = raw.trim();
    if purpose.is_empty() {
        return fail("子 Agent 要有用途。它看不到主对话，这段说明就是它唯一的职责来源。");
    }
    if purpose.chars().count() > 4000 {
        return fail("用途太长了，4000 个字以内。");
    }
    Ok(purpose.to_string())
}

pub(super) fn clean_tools(raw: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let name = item.trim();
        if name.is_empty() {
            continue;
        }
        if name.chars().count() > 120 {
            return fail("工具名太长了。");
        }
        if BLOCKED_TOOLS.contains(&name) {
            return fail(format!(
                "「{name}」不能分配给子 Agent：它要么会递归、要么会碰宿主状态或你的桌面。"
            ));
        }
        if !out.iter().any(|x| x == name) {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

pub(super) fn clean_mode(raw: &str) -> Result<String> {
    match raw.trim() {
        "read_only" => Ok("read_only".into()),
        "default" => Ok("default".into()),
        "full" => Ok("full".into()),
        _ => fail("权限天花板只能是 read_only / default / full。"),
    }
}

fn clean_model(
    conn: &Connection,
    endpoint_id: Option<String>,
    model: Option<String>,
) -> Result<(Option<String>, Option<String>)> {
    let endpoint_id = endpoint_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = model
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (endpoint_id, model) {
        (None, None) => Ok((None, None)),
        (Some(endpoint_id), Some(model)) => {
            if db::get_endpoint(conn, &endpoint_id)?.is_none() {
                return fail("指定的接入点不见了。刷新接入点列表，再选一次。");
            }
            Ok((Some(endpoint_id), Some(model)))
        }
        _ => fail("模型和接入点要么都选，要么都不选（都不选 = 继承调用方）。"),
    }
}

/// 项目必须存在（归档与否由调用方决定）。
fn ensure_project_exists(conn: &Connection, project_id: &str) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
        params![project_id],
        |r| r.get(0),
    )?;
    if !exists {
        return fail("有项目不在了，刷新项目列表后再试。");
    }
    Ok(())
}

/// 名称全局唯一。`except` 是「改自己」时排除的 id。
fn name_taken(conn: &Connection, name: &str, except: Option<&str>) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM subagents WHERE name = ?1 AND (?2 IS NULL OR id <> ?2)",
        params![name, except],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

/// 关联项目列表规范化：去空、去重、保序。
///
/// `current` 是这条定义**已经**关联的项目（新建时为空）。新增的必须存在且在
/// 建；已有的允许保留（哪怕项目后来归档了）和移除——归档项目是只读记录，但
/// 解除应用是清理，不是修改项目。
fn clean_project_ids(
    conn: &Connection,
    raw: &[String],
    current: &[String],
) -> Result<Vec<String>> {
    let current_set: HashSet<&str> = current.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let id = item.trim();
        if id.is_empty() || out.iter().any(|x| x == id) {
            continue;
        }
        if current_set.contains(id) {
            ensure_project_exists(conn, id)?;
        } else {
            project::ensure_active(conn, id)?;
        }
        out.push(id.to_string());
    }
    Ok(out)
}

fn project_ids_of(conn: &Connection, subagent_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT project_id FROM subagent_projects
         WHERE subagent_id = ?1 ORDER BY created_at ASC, project_id ASC",
    )?;
    let rows = stmt.query_map(params![subagent_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 一次读出全部关联，避免列表 N+1。
fn project_ids_map(conn: &Connection) -> Result<HashMap<String, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT subagent_id, project_id FROM subagent_projects
         ORDER BY created_at ASC, project_id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (subagent_id, project_id) = row?;
        map.entry(subagent_id).or_default().push(project_id);
    }
    Ok(map)
}

/// 全局定义列表（管理界面用）。
pub fn list(conn: &Connection) -> Result<Vec<Subagent>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, purpose, endpoint_id, model, tools_json,
                mode_ceiling, background_ok, read_project_docs, enabled, built_in,
                created_at, updated_at
         FROM subagents ORDER BY created_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], read_subagent)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    let mut projects = project_ids_map(conn)?;
    for agent in &mut out {
        agent.project_ids = projects.remove(&agent.id).unwrap_or_default();
    }
    Ok(out)
}

/// 某个项目应用到的定义（运行时快照用）。
///
/// 不在这里校验项目在建/归档：调用方已经通过 `project::active_id_for_session`
/// 解析过，重复检查只会引入两次查询之间的 TOCTOU。
pub fn list_for_project(conn: &Connection, project_id: &str) -> Result<Vec<Subagent>> {
    let mut stmt = conn.prepare(
        "SELECT s.id, s.name, s.purpose, s.endpoint_id, s.model, s.tools_json,
                s.mode_ceiling, s.background_ok, s.read_project_docs, s.enabled, s.built_in,
                s.created_at, s.updated_at
         FROM subagents s
         JOIN subagent_projects sp ON sp.subagent_id = s.id
         WHERE sp.project_id = ?1
         ORDER BY s.created_at ASC, s.id ASC",
    )?;
    let rows = stmt.query_map(params![project_id], read_subagent)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    let mut projects = project_ids_map(conn)?;
    for agent in &mut out {
        agent.project_ids = projects.remove(&agent.id).unwrap_or_default();
    }
    Ok(out)
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<Subagent>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, purpose, endpoint_id, model, tools_json,
                mode_ceiling, background_ok, read_project_docs, enabled, built_in,
                created_at, updated_at
         FROM subagents WHERE id = ?1",
    )?;
    let mut agent = stmt.query_row(params![id], read_subagent).optional()?;
    if let Some(agent) = agent.as_mut() {
        agent.project_ids = project_ids_of(conn, &agent.id)?;
    }
    Ok(agent)
}

fn read_subagent(r: &rusqlite::Row<'_>) -> rusqlite::Result<Subagent> {
    let tools_json: String = r.get(5)?;
    Ok(Subagent {
        id: r.get(0)?,
        project_ids: Vec::new(), // 由调用方补
        name: r.get(1)?,
        purpose: r.get(2)?,
        endpoint_id: r.get(3)?,
        model: r.get(4)?,
        tools: serde_json::from_str(&tools_json).unwrap_or_default(),
        mode_ceiling: r.get(6)?,
        background_ok: r.get::<_, i64>(7)? != 0,
        read_project_docs: r.get::<_, i64>(8)? != 0,
        enabled: r.get::<_, i64>(9)? != 0,
        built_in: r.get::<_, i64>(10)? != 0,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

pub fn create(conn: &Connection, draft: SubagentDraft) -> Result<Subagent> {
    let name = clean_name(&draft.name)?;
    let purpose = clean_purpose(&draft.purpose)?;
    let tools = clean_tools(&draft.tools)?;
    let mode_ceiling = clean_mode(&draft.mode_ceiling)?;
    let (endpoint_id, model) = clean_model(conn, draft.endpoint_id, draft.model)?;
    if name_taken(conn, &name, None)? {
        return fail(format!("已经有一个叫「{name}」的子 Agent 了（名字全局唯一）。"));
    }
    let project_ids = clean_project_ids(conn, &draft.project_ids, &[])?;
    insert(
        conn,
        SubagentDraft {
            name,
            purpose,
            project_ids,
            endpoint_id,
            model,
            tools,
            mode_ceiling,
            background_ok: draft.background_ok,
            read_project_docs: draft.read_project_docs,
            enabled: draft.enabled,
        },
        false,
    )
}

/// 已经校验过的定义落库：一行定义 + 若干条关联。
///
/// 校验（字段、全局重名、项目在建）全部由调用方做完。`duplicate` 用同一条路，
/// 但它复制的是**已经合法存在**的配置，所以只要求项目行还在、不要求在建。
fn insert(conn: &Connection, draft: SubagentDraft, built_in: bool) -> Result<Subagent> {
    let id = db::new_id();
    let now = db::now_ms();
    let tools_json = serde_json::to_string(&draft.tools)?;
    let project_ids = draft.project_ids.clone();
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO subagents
           (id, name, purpose, endpoint_id, model, tools_json,
            mode_ceiling, background_ok, read_project_docs, enabled, built_in,
            created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            id,
            draft.name,
            draft.purpose,
            draft.endpoint_id,
            draft.model,
            tools_json,
            draft.mode_ceiling,
            draft.background_ok as i64,
            draft.read_project_docs as i64,
            draft.enabled as i64,
            built_in as i64,
            now,
        ],
    )?;
    for project_id in &project_ids {
        tx.execute(
            "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![id, project_id, now],
        )?;
    }
    tx.commit()?;
    Ok(Subagent {
        id,
        project_ids,
        name: draft.name,
        purpose: draft.purpose,
        endpoint_id: draft.endpoint_id,
        model: draft.model,
        tools: draft.tools,
        mode_ceiling: draft.mode_ceiling,
        background_ok: draft.background_ok,
        read_project_docs: draft.read_project_docs,
        enabled: draft.enabled,
        built_in,
        created_at: now,
        updated_at: now,
    })
}

pub fn update(conn: &Connection, id: &str, draft: SubagentDraft) -> Result<Subagent> {
    let current = match get(conn, id)? {
        Some(s) => s,
        None => return fail("这个子 Agent 不见了。"),
    };
    if current.built_in {
        return fail("内置子 Agent 不能修改，请复制为自定义后再改。");
    }

    let name = clean_name(&draft.name)?;
    let purpose = clean_purpose(&draft.purpose)?;
    let tools = clean_tools(&draft.tools)?;
    let mode_ceiling = clean_mode(&draft.mode_ceiling)?;
    let (endpoint_id, model) = clean_model(conn, draft.endpoint_id, draft.model)?;
    if name_taken(conn, &name, Some(id))? {
        return fail(format!("已经有一个叫「{name}」的子 Agent 了（名字全局唯一）。"));
    }
    let project_ids = clean_project_ids(conn, &draft.project_ids, &current.project_ids)?;

    let now = db::now_ms();
    let tools_json = serde_json::to_string(&tools)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE subagents SET
           name = ?2, purpose = ?3, endpoint_id = ?4, model = ?5, tools_json = ?6,
           mode_ceiling = ?7, background_ok = ?8, read_project_docs = ?9,
           enabled = ?10, updated_at = ?11
         WHERE id = ?1",
        params![
            id,
            name,
            purpose,
            endpoint_id,
            model,
            tools_json,
            mode_ceiling,
            draft.background_ok as i64,
            draft.read_project_docs as i64,
            draft.enabled as i64,
            now,
        ],
    )?;

    let wanted: HashSet<&str> = project_ids.iter().map(|s| s.as_str()).collect();
    for old in &current.project_ids {
        if !wanted.contains(old.as_str()) {
            tx.execute(
                "DELETE FROM subagent_projects WHERE subagent_id = ?1 AND project_id = ?2",
                params![id, old],
            )?;
        }
    }
    let existing: HashSet<&str> = current.project_ids.iter().map(|s| s.as_str()).collect();
    for project_id in &project_ids {
        if !existing.contains(project_id.as_str()) {
            tx.execute(
                "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![id, project_id, now],
            )?;
        }
    }
    tx.commit()?;

    Ok(Subagent {
        id: id.to_string(),
        project_ids,
        name,
        purpose,
        endpoint_id,
        model,
        tools,
        mode_ceiling,
        background_ok: draft.background_ok,
        read_project_docs: draft.read_project_docs,
        enabled: draft.enabled,
        built_in: current.built_in,
        created_at: current.created_at,
        updated_at: now,
    })
}

pub fn delete(conn: &Connection, id: &str) -> Result<()> {
    let Some(current) = get(conn, id)? else {
        return fail("这个子 Agent 不见了。");
    };
    if current.built_in {
        return fail("内置子 Agent 不能删除，可以停用或复制为自定义。");
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM subagent_projects WHERE subagent_id = ?1",
        params![id],
    )?;
    tx.execute("DELETE FROM subagents WHERE id = ?1", params![id])?;
    tx.commit()?;
    Ok(())
}

/// 复制一份定义。名字自动加「副本」，重名就继续加序号；关联项目照抄
/// （包括归档项目——复制是对源定义的忠实复制，运行期归档项目本来就不生效）。
pub fn duplicate(conn: &Connection, id: &str) -> Result<Subagent> {
    let source = match get(conn, id)? {
        Some(s) => s,
        None => return fail("这个子 Agent 不见了。"),
    };

    let mut n = 1;
    let name = loop {
        let suffix = if n == 1 {
            " 副本".to_string()
        } else {
            format!(" 副本 {n}")
        };
        let keep = 40usize.saturating_sub(suffix.chars().count());
        let base: String = source.name.chars().take(keep).collect();
        let candidate = format!("{base}{suffix}");
        if !name_taken(conn, &candidate, None)? {
            break candidate;
        }
        n += 1;
        if n > 50 {
            return fail("这个名字的副本太多了，先改个名。");
        }
    };

    // 关联照抄，包括归档项目：把源定义的清单当作「已有」传进去，就只检查项目行
    // 还在，不再要求在建。源定义是合法配置，字段不需要重新校验。
    let project_ids = clean_project_ids(conn, &source.project_ids, &source.project_ids)?;
    insert(
        conn,
        SubagentDraft {
            name,
            purpose: source.purpose,
            project_ids,
            endpoint_id: source.endpoint_id,
            model: source.model,
            tools: source.tools,
            mode_ceiling: source.mode_ceiling,
            background_ok: source.background_ok,
            read_project_docs: source.read_project_docs,
            enabled: source.enabled,
        },
        false,
    )
}

/// 只改应用项目列表。内置行内容只读，但项目关联可以改：设置面板和项目侧
/// 弹窗都写这一张关联表；普通行也能用。
pub fn set_projects(conn: &Connection, id: &str, project_ids: &[String]) -> Result<Subagent> {
    let current = match get(conn, id)? {
        Some(s) => s,
        None => return fail("这个子 Agent 不见了。"),
    };
    let wanted = clean_project_ids(conn, project_ids, &current.project_ids)?;
    let wanted_set: HashSet<&str> = wanted.iter().map(|s| s.as_str()).collect();
    let existing_set: HashSet<&str> = current.project_ids.iter().map(|s| s.as_str()).collect();
    let now = db::now_ms();
    let tx = conn.unchecked_transaction()?;
    for old in &current.project_ids {
        if !wanted_set.contains(old.as_str()) {
            tx.execute(
                "DELETE FROM subagent_projects WHERE subagent_id = ?1 AND project_id = ?2",
                params![id, old],
            )?;
        }
    }
    for project_id in &wanted {
        if !existing_set.contains(project_id.as_str()) {
            tx.execute(
                "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![id, project_id, now],
            )?;
        }
    }
    tx.execute(
        "UPDATE subagents SET updated_at = ?2 WHERE id = ?1",
        params![id, now],
    )?;
    tx.commit()?;
    Ok(Subagent {
        project_ids: wanted,
        updated_at: now,
        ..current
    })
}

/// 只切换启用状态。内置行不能走 `update`，停用/启用走这一条；普通行也能用。
pub fn set_enabled(conn: &Connection, id: &str, enabled: bool) -> Result<Subagent> {
    let current = match get(conn, id)? {
        Some(s) => s,
        None => return fail("这个子 Agent 不见了。"),
    };
    let now = db::now_ms();
    conn.execute(
        "UPDATE subagents SET enabled = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, enabled as i64, now],
    )?;
    Ok(Subagent {
        enabled,
        updated_at: now,
        ..current
    })
}

/// 一个项目应用哪些子 Agent：全量替换这个项目的关联，其他项目不动。
///
/// 项目侧弹窗的保存路径。归档项目不允许进入这里（菜单本来就不给归档项目）。
pub fn set_project_subagents(
    conn: &Connection,
    project_id: &str,
    subagent_ids: &[String],
) -> Result<()> {
    project::ensure_active(conn, project_id)?;

    let mut wanted: Vec<String> = Vec::new();
    for item in subagent_ids {
        let id = item.trim();
        if id.is_empty() || wanted.iter().any(|x| x == id) {
            continue;
        }
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM subagents WHERE id = ?1)",
            params![id],
            |r| r.get(0),
        )?;
        if !exists {
            return fail("有子 Agent 已经不见了，刷新后再试。");
        }
        wanted.push(id.to_string());
    }

    let mut stmt = conn.prepare(
        "SELECT subagent_id FROM subagent_projects WHERE project_id = ?1",
    )?;
    let rows = stmt.query_map(params![project_id], |r| r.get::<_, String>(0))?;
    let mut current = Vec::new();
    for row in rows {
        current.push(row?);
    }
    drop(stmt);

    let now = db::now_ms();
    let tx = conn.unchecked_transaction()?;
    for old in &current {
        if !wanted.iter().any(|x| x == old) {
            tx.execute(
                "DELETE FROM subagent_projects WHERE project_id = ?1 AND subagent_id = ?2",
                params![project_id, old],
            )?;
        }
    }
    for id in &wanted {
        if !current.iter().any(|x| x == id) {
            tx.execute(
                "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![id, project_id, now],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// 这条定义是否应用到了这个项目。运行期最后一道归属校验。
pub fn is_associated(
    conn: &Connection,
    subagent_id: &str,
    project_id: &str,
) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM subagent_projects WHERE subagent_id = ?1 AND project_id = ?2",
        params![subagent_id, project_id],
        |r| r.get(0),
    )?;
    Ok(count > 0)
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
                "kivai-subagent-test-{tag}-{}.sqlite",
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

    fn draft(name: &str) -> SubagentDraft {
        SubagentDraft {
            name: name.into(),
            purpose: "只读审查代码".into(),
            project_ids: Vec::new(),
            endpoint_id: None,
            model: None,
            tools: vec!["kivai_read_file".into()],
            mode_ceiling: "read_only".into(),
            background_ok: false,
            read_project_docs: true,
            enabled: true,
        }
    }

    fn with_projects(mut d: SubagentDraft, ids: &[&str]) -> SubagentDraft {
        d.project_ids = ids.iter().map(|s| (*s).to_string()).collect();
        d
    }

    fn project(conn: &Connection, tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "kivai-subagent-dir-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        crate::deep::project::create(conn, tag, &dir.to_string_lossy())
            .unwrap()
            .id
    }

    #[test]
    fn definitions_are_global_and_only_apply_to_linked_projects() {
        let tmp = TempDb::new("global");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        let agent = create(&conn, with_projects(draft("审查"), &[&a])).unwrap();

        assert_eq!(list(&conn).unwrap().len(), 1);
        assert_eq!(list_for_project(&conn, &a).unwrap().len(), 1);
        assert!(list_for_project(&conn, &b).unwrap().is_empty());
        assert!(is_associated(&conn, &agent.id, &a).unwrap());
        assert!(!is_associated(&conn, &agent.id, &b).unwrap());
    }

    #[test]
    fn names_are_globally_unique_across_projects() {
        let tmp = TempDb::new("names");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        create(&conn, with_projects(draft("审查"), &[&a])).unwrap();
        assert!(
            create(&conn, with_projects(draft("审查"), &[&b])).is_err(),
            "跨项目重名也要拒"
        );

        let other = create(&conn, with_projects(draft("写文档"), &[&b])).unwrap();
        let mut d = draft("审查");
        d.project_ids = vec![b];
        assert!(update(&conn, &other.id, d).is_err(), "改成已存在的名字要拒");
    }

    #[test]
    fn zero_associations_is_allowed_but_invisible() {
        let tmp = TempDb::new("zero");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let agent = create(&conn, draft("审查")).unwrap();
        assert!(agent.project_ids.is_empty());
        assert_eq!(list(&conn).unwrap().len(), 1);
        assert!(list_for_project(&conn, &a).unwrap().is_empty());
    }

    #[test]
    fn update_replaces_the_whole_association_list() {
        let tmp = TempDb::new("replace");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        let agent = create(&conn, with_projects(draft("审查"), &[&a])).unwrap();

        let updated = update(&conn, &agent.id, with_projects(draft("审查"), &[&b])).unwrap();
        assert_eq!(updated.project_ids, vec![b.clone()]);
        assert!(list_for_project(&conn, &a).unwrap().is_empty());
        assert_eq!(list_for_project(&conn, &b).unwrap().len(), 1);

        update(&conn, &agent.id, draft("审查")).unwrap();
        assert!(list_for_project(&conn, &b).unwrap().is_empty());
    }

    #[test]
    fn archived_projects_cannot_be_added_but_keep_existing_links() {
        let tmp = TempDb::new("archived");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let agent = create(&conn, with_projects(draft("审查"), &[&a])).unwrap();
        crate::deep::project::archive(&conn, &a).unwrap();

        // 已关联的归档项目可以保留，也可以取消。
        let kept = update(&conn, &agent.id, with_projects(draft("审查"), &[&a])).unwrap();
        assert_eq!(kept.project_ids, vec![a.clone()]);
        update(&conn, &agent.id, draft("审查")).unwrap();

        // 新增归档项目要拒；项目侧全量替换也不允许归档项目。
        let mut d = draft("写文档");
        d.project_ids = vec![a.clone()];
        assert!(create(&conn, d).is_err());
        assert!(set_project_subagents(&conn, &a, &[]).is_err());
    }

    #[test]
    fn delete_removes_definition_and_its_links() {
        let tmp = TempDb::new("delete");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let agent = create(&conn, with_projects(draft("审查"), &[&a])).unwrap();
        delete(&conn, &agent.id).unwrap();
        assert!(list(&conn).unwrap().is_empty());
        assert!(list_for_project(&conn, &a).unwrap().is_empty());
        let links: i64 = conn
            .query_row("SELECT COUNT(*) FROM subagent_projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);
    }

    #[test]
    fn deleting_a_project_keeps_the_definition_and_drops_only_the_link() {
        let tmp = TempDb::new("project-delete");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        let agent = create(&conn, with_projects(draft("审查"), &[&a, &b])).unwrap();
        // 项目里的会话、消息、压缩摘要都要跟着项目走。摘要是没有外键的那一张，
        // 漏删的话删完项目还会留一条谁都读不到的孤儿行。
        let session = db::create_session(&conn, Some(&a), None, None).unwrap();
        let msg = db::append_message(&conn, &session.id, "user", "早就该被压掉了", None, None, None)
            .unwrap();
        conn.execute(
            "INSERT INTO session_summaries
                 (session_id, summary, upto_message_id, upto_created_at, covered_count,
                  deep_on, created_at)
             VALUES (?1, '摘要', ?2, 0, 1, 1, 0)",
            params![session.id, msg.id],
        )
        .unwrap();

        db::delete_project_data(&conn, &a).unwrap();
        let kept = get(&conn, &agent.id).unwrap().unwrap();
        assert_eq!(kept.project_ids, vec![b.clone()]);
        assert!(list_for_project(&conn, &a).unwrap().is_empty());
        assert_eq!(list_for_project(&conn, &b).unwrap().len(), 1);
        for (table, sql) in [
            ("sessions", "SELECT COUNT(*) FROM sessions WHERE project_id = ?1"),
            ("messages", "SELECT COUNT(*) FROM messages WHERE session_id = ?1"),
            ("session_summaries", "SELECT COUNT(*) FROM session_summaries WHERE session_id = ?1"),
        ] {
            let count: i64 = conn.query_row(sql, params![session.id], |r| r.get(0)).unwrap();
            assert_eq!(count, 0, "{table} 没跟着项目删干净");
        }
    }

    #[test]
    fn duplicate_copies_associations_and_uses_a_global_unique_name() {
        let tmp = TempDb::new("duplicate");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        let agent = create(&conn, with_projects(draft("审查"), &[&a, &b])).unwrap();
        // 复制是对源配置的忠实复制：归档项目也照抄（运行期它本来就不生效）。
        crate::deep::project::archive(&conn, &b).unwrap();

        let copy = duplicate(&conn, &agent.id).unwrap();
        assert_eq!(copy.name, "审查 副本");
        assert_eq!(copy.project_ids.len(), 2);
        assert!(copy.project_ids.contains(&b), "归档项目的关联也要复制");
        assert_eq!(list(&conn).unwrap().len(), 2);
    }

    #[test]
    fn project_side_save_replaces_only_that_projects_links() {
        let tmp = TempDb::new("project-side");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        let first = create(&conn, with_projects(draft("审查"), &[&a])).unwrap();
        let second = create(&conn, with_projects(draft("写文档"), &[&b])).unwrap();

        set_project_subagents(&conn, &a, &[second.id.clone()]).unwrap();
        assert!(list_for_project(&conn, &a)
            .unwrap()
            .iter()
            .all(|x| x.id != first.id));
        assert_eq!(list_for_project(&conn, &a).unwrap()[0].id, second.id);
        // 另一个项目的关系不受影响。
        assert_eq!(list_for_project(&conn, &b).unwrap()[0].id, second.id);
        // 定义还在，只是不再应用到这个项目。
        assert!(get(&conn, &first.id).unwrap().is_some());
        assert!(first.project_ids.contains(&a));
    }

    #[test]
    fn set_project_subagents_rejects_unknown_definitions() {
        let tmp = TempDb::new("unknown");
        let conn = db::open(tmp.path()).unwrap();
        let a = project(&conn, "A");
        assert!(set_project_subagents(&conn, &a, &["nope".into()]).is_err());
    }

    #[test]
    fn blocked_tools_cannot_be_assigned() {
        let tmp = TempDb::new("blocked");
        let conn = db::open(tmp.path()).unwrap();
        let mut d = draft("审查");
        d.tools = vec!["kivai_output".into()];
        assert!(create(&conn, d).is_err());
    }

    #[test]
    fn model_and_endpoint_are_all_or_nothing() {
        let tmp = TempDb::new("model");
        let conn = db::open(tmp.path()).unwrap();
        let mut d = draft("审查");
        d.model = Some("qwen".into());
        assert!(create(&conn, d).is_err());
    }

    #[test]
    fn builtin_definitions_are_read_only_but_can_toggle_and_duplicate() {
        let tmp = TempDb::new("builtin");
        let conn = db::open(tmp.path()).unwrap();
        crate::deep::supervisor::builtin::sync(&conn).unwrap();
        let builtin = get(&conn, "builtin-explore").unwrap().unwrap();
        assert!(builtin.built_in);
        assert!(update(&conn, &builtin.id, draft("改名")).is_err());
        assert!(delete(&conn, &builtin.id).is_err());
        assert!(get(&conn, &builtin.id).unwrap().is_some());

        assert!(!set_enabled(&conn, &builtin.id, false).unwrap().enabled);
        assert!(!get(&conn, &builtin.id).unwrap().unwrap().enabled);
        assert!(set_enabled(&conn, &builtin.id, true).unwrap().enabled);

        // 内容只读，但应用项目可以改（内置默认应用到所有在建项目）。
        let a = project(&conn, "A");
        let b = project(&conn, "B");
        let original = get(&conn, &builtin.id).unwrap().unwrap();
        assert_eq!(original.project_ids.len(), 2);
        let narrowed = set_projects(&conn, &builtin.id, &[a.clone()]).unwrap();
        assert_eq!(narrowed.project_ids, vec![a.clone()]);
        assert_eq!(narrowed.name, original.name);
        assert_eq!(narrowed.purpose, original.purpose);
        assert_eq!(narrowed.tools, original.tools);
        assert!(narrowed.built_in);
        assert!(list_for_project(&conn, &a)
            .unwrap()
            .iter()
            .any(|x| x.id == builtin.id));
        assert!(list_for_project(&conn, &b)
            .unwrap()
            .iter()
            .all(|x| x.id != builtin.id));
        let restored = set_projects(&conn, &builtin.id, &[a.clone(), b.clone()]).unwrap();
        assert_eq!(restored.project_ids, vec![a, b]);

        let copy = duplicate(&conn, &builtin.id).unwrap();
        assert!(!copy.built_in);
        assert_eq!(copy.name, "探索 副本");
        let edited = update(&conn, &copy.id, draft(&copy.name)).unwrap();
        assert!(!edited.built_in);
        delete(&conn, &copy.id).unwrap();
    }
}
