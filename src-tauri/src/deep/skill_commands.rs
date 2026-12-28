//! 技能管理命令：界面用的读写入口。
//!
//! 这些命令**不经过模型工具的门禁**——它们是用户点出来的动作，不是模型发起的。
//! 但路径边界仍然由 [`crate::deep::skills`] 自己守：作用域只能是项目根或全局根，
//! 目录名必须是一层安全的名字，写盘前 canonicalize 后必须落在根内。
//!
//! 技能管理侧栏是**跨项目**的：列表按筛选选中的项目 + 全局扫描，每一条都带
//! `projectId`；之后的读、写、归档、采纳都按这个 id 解析项目根，不再跟当前会话走。
//! 全局技能**总是**扫描（取消勾选只是不显示），因为项目技能和全局的同名判定
//! 需要这份清单；全局的 `shadowed` 只按勾选的项目算，不做跨项目并集。
//! 自动化里的「技能维护」归档记录仍然只看当前会话的项目 + 全局（这是当时的
//! 约定），所以那一条命令继续用 `sessionId`。

use crate::deep::curator::{self, ArchivedSkill, CuratorReport, CuratorSettings, CuratorStatus};
use crate::deep::skill_import;
use crate::deep::skill_index::{self, IndexSettings};
use crate::deep::skill_review::{self, ReviewSettings, ReviewStatus};
use crate::deep::skill_state;
use crate::deep::skills::{self, Origin, Roots, Scope};
use crate::error::{KivaiError, Result, fail};
use crate::state::AppState;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tauri::State;

/// 按 `projectId` 解析项目根；全局技能传 `None`。
fn project_roots(state: &AppState, project_id: Option<&str>) -> Result<Roots> {
    let project = match project_id {
        Some(id) if !id.is_empty() => Some(PathBuf::from(
            state.with_db(|conn| crate::deep::project::path(conn, id))?,
        )),
        _ => None,
    };
    Ok(Roots::new(project, state.skills_root()))
}

/// 当前会话的项目根。只给自动化里的技能维护/归档恢复用——那两块的数据范围
/// 仍然是「当前项目 + 全局」。
fn session_roots(state: &AppState, session_id: Option<&str>) -> Result<Roots> {
    let project = match session_id {
        Some(id) if !id.is_empty() => state
            .with_db(|conn| crate::db::session_root_dir(conn, id))?
            .map(PathBuf::from),
        _ => None,
    };
    Ok(Roots::new(project, state.skills_root()))
}

struct ProjectRoot {
    id: String,
    name: String,
    path: PathBuf,
}

/// 所有在建项目。归档项目是只读记录，不参与技能列表/操作。
fn active_projects(state: &AppState) -> Result<Vec<ProjectRoot>> {
    let list = state.with_db(|conn| crate::deep::project::list(conn, false))?;
    Ok(list
        .into_iter()
        .map(|p| ProjectRoot {
            id: p.id,
            name: p.name,
            path: PathBuf::from(p.path),
        })
        .collect())
}

fn check_scope(scope: Scope, origin: Origin) -> Result<()> {
    if origin.scope() == scope {
        Ok(())
    } else {
        fail("作用域和来源对不上：项目技能只能来自项目目录，全局技能只能来自全局目录。")
    }
}

/// 保存时「要放到哪」：目标作用域和对应的项目根。
///
/// 规则（用户 2026-11-17 定）：项目技能的下拉只能选全局，不能直接跨项目；
/// 全局技能可以选任意在建项目。目标来源固定——项目落 `.kivai/skills`，
/// 全局落全局技能根，`Origin::Agents` 永远不是迁移目标。
fn save_target(
    state: &AppState,
    project_id: Option<&str>,
    scope: Scope,
    target_scope: Option<Scope>,
    target_project_id: Option<String>,
) -> Result<(Roots, Origin)> {
    let target_scope = target_scope.unwrap_or(scope);
    if target_scope == Scope::Global {
        return Ok((project_roots(state, None)?, Origin::Global));
    }
    let target_id = match scope {
        Scope::Project => {
            let current = project_id.unwrap_or("");
            if let Some(id) = target_project_id.as_deref() {
                if !id.is_empty() && id != current {
                    return fail(
                        "项目技能不能直接移到另一个项目；先移到全局，再从全局选目标项目。",
                    );
                }
            }
            current.to_string()
        }
        Scope::Global => target_project_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| KivaiError::Msg("没有选择要移到哪个项目。".to_string()))?,
    };
    let projects = active_projects(state)?;
    if !projects.iter().any(|project| project.id == target_id) {
        return fail("目标项目不在建项目列表里（可能已经归档或删除）。");
    }
    Ok((project_roots(state, Some(&target_id))?, Origin::Kivai))
}

/// 列表项：技能本身的字段 + 它属于哪个项目（全局是 `null`）。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillListItem {
    #[serde(flatten)]
    pub skill: skills::SkillSummary,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftListItem {
    #[serde(flatten)]
    pub draft: skills::DraftSummary,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
}

/// 左栏「归档技能」的一条：归档记录 + 它属于哪个项目（全局是 `null`）。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedListItem {
    #[serde(flatten)]
    pub skill: ArchivedSkill,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
}

/// 列出筛选选中的项目 + 全局的技能，包括被覆盖和同名冲突的条目。
///
/// `project_ids` 是左栏筛选里勾选的项目；空数组表示只要全局。全局**始终**扫描，
/// 即使界面没勾选全局——项目技能和全局的同名判定需要它。每个项目单独扫描、单独
/// 做同名标注；同名技能跨项目互不相干，所以不能把全部条目拼在一起再标冲突。
#[tauri::command]
pub async fn list_skills(
    state: State<'_, AppState>,
    project_ids: Vec<String>,
) -> Result<Vec<SkillListItem>> {
    let projects = active_projects(&state)?;
    let selected: HashSet<&str> = project_ids.iter().map(String::as_str).collect();
    let mut project_names = HashSet::new();
    let mut out = Vec::new();
    for project in projects
        .iter()
        .filter(|project| selected.contains(project.id.as_str()))
    {
        let entries = skills::scan_project(&project.path);
        for entry in &entries {
            // 停用的项目技能等于不在场：模型读的是全局那一份，界面上也不该
            // 再把它标成「被项目同名技能覆盖」。
            if entry.enabled {
                project_names.insert(entry.name.to_lowercase());
            }
        }
        for entry in entries {
            out.push(SkillListItem {
                skill: skills::SkillSummary::from(&entry),
                project_id: Some(project.id.clone()),
                project_name: Some(project.name.clone()),
            });
        }
    }
    for entry in skills::scan_global(&state.skills_root(), &project_names) {
        out.push(SkillListItem {
            skill: skills::SkillSummary::from(&entry),
            project_id: None,
            project_name: None,
        });
    }
    Ok(out)
}

/// 列出筛选选中的项目 + 全局的归档记录。左栏「归档技能」分区用。
///
/// 和 [`list_skills`] 同一套范围：项目只读勾选的那些，全局只在勾选全局时读。
/// 归档不进索引、不参与同名比较，所以这里不需要「全局始终扫描」那条规矩。
#[tauri::command]
pub async fn list_archived_skills(
    state: State<'_, AppState>,
    project_ids: Vec<String>,
    include_global: bool,
) -> Result<Vec<ArchivedListItem>> {
    let projects = active_projects(&state)?;
    let selected: HashSet<&str> = project_ids.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for project in projects
        .iter()
        .filter(|project| selected.contains(project.id.as_str()))
    {
        let roots = Roots::new(Some(project.path.clone()), state.skills_root());
        for origin in [Origin::Agents, Origin::Kivai] {
            let Some(root) = roots.origin_dir(origin) else {
                continue;
            };
            for skill in curator::archived_in(origin, &root) {
                out.push(ArchivedListItem {
                    skill,
                    project_id: Some(project.id.clone()),
                    project_name: Some(project.name.clone()),
                });
            }
        }
    }
    if include_global {
        for skill in curator::archived_in(Origin::Global, &state.skills_root()) {
            out.push(ArchivedListItem {
                skill,
                project_id: None,
                project_name: None,
            });
        }
    }
    out.sort_by(|a, b| {
        b.skill
            .archived_at
            .cmp(&a.skill.archived_at)
            .then_with(|| a.skill.name.cmp(&b.skill.name))
    });
    Ok(out)
}

/// 读一条归档技能的正文（只读预览）。
#[tauri::command]
pub async fn read_archived_skill(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    archive_name: String,
) -> Result<curator::ArchivedDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    curator::read_archived(&roots, origin, &archive_name).map_err(KivaiError::Msg)
}

/// 彻底删除一条归档。不可恢复，界面侧已经确认过。
#[tauri::command]
pub async fn delete_archived_skill(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    archive_name: String,
) -> Result<()> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    curator::delete_archived(&roots, origin, &archive_name).map_err(KivaiError::Msg)?;
    skills::bump_generation();
    Ok(())
}

/// 读一条技能的完整内容。用 `scope` + `origin` + 目录名精确定位。
#[tauri::command]
pub async fn read_skill(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    skills::read_detail(&entry).map_err(KivaiError::Msg)
}

/// 列一条技能的历史版本（保存前留下的旧版），从新到旧。
#[tauri::command]
pub async fn list_skill_history(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<Vec<skills::HistoryEntry>> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::history(&roots, origin, &name).map_err(KivaiError::Msg)
}

/// 读一份历史快照的原文。
#[tauri::command]
pub async fn read_skill_history(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    file: String,
) -> Result<String> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::read_history(&roots, origin, &name, &file).map_err(KivaiError::Msg)
}

/// 把当前技能恢复到某一版历史。恢复前会把现在这一版也存进历史。
#[tauri::command]
pub async fn restore_skill_history(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    file: String,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::restore_history(&roots, origin, &name, &file).map_err(KivaiError::Msg)
}

/// 保存已有技能的描述和正文，也可以改名、换作用域。其它 frontmatter 字段原样保留。
#[tauri::command]
pub async fn save_skill(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    description: String,
    body: String,
    new_name: Option<String>,
    target_scope: Option<Scope>,
    target_project_id: Option<String>,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let source = project_roots(&state, project_id.as_deref())?;
    let (target, target_origin) = save_target(
        &state,
        project_id.as_deref(),
        scope,
        target_scope,
        target_project_id,
    )?;
    let new_name = new_name.unwrap_or_else(|| name.clone());
    let new_name = new_name.trim().to_string();
    skills::validate_name(&new_name).map_err(KivaiError::Msg)?;
    // `.agents` 是项目自带的资产：维护可以放开内容，但不放开改名和换位置。
    if origin.is_external() && (target_origin != origin || new_name != name) {
        return fail("项目自带的技能（.agents）不能改名或换作用域。");
    }
    if target_origin == origin && new_name == name {
        return skills::save(&source, origin, &name, &description, &body)
            .map_err(KivaiError::Msg);
    }
    skills::relocate(&source, origin, &name, &target, target_origin, &new_name)
        .map_err(KivaiError::Msg)?;
    skills::save_named(
        &target,
        target_origin,
        &new_name,
        &description,
        &body,
        Some(&new_name),
    )
    .map_err(KivaiError::Msg)
}

/// 用户手工新建一条技能（2026-12-11 定的入口：技能左栏导入图标旁的 `＋`）。
///
/// 目标只能是 Kivai 自己的来源：项目 `.kivai/skills` 或全局技能根；`.agents`
/// 是项目自带资产，拒绝在这里建。目录名重名时由 `skills::create` 拒绝。
#[tauri::command]
pub async fn create_skill(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    description: String,
    body: String,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    if origin.is_external() {
        return fail("不能在项目自带的 .agents 目录里新建技能。");
    }
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::create(&roots, origin, &name, &description, &body).map_err(KivaiError::Msg)
}

/// 归档一条技能。移到 `.archive/`，不删。
#[tauri::command]
pub async fn archive_skill(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<()> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::archive(&roots, origin, &name).map_err(KivaiError::Msg)
}

/// 列出筛选选中的项目 + 全局的待审核草稿。
///
/// 草稿不参与同名比较，所以这里严格按展示范围读：`include_global` 为 false 时
/// 连全局草稿都不扫（取消勾选全局等下次勾上再读，没有正确性问题）。
#[tauri::command]
pub async fn list_skill_drafts(
    state: State<'_, AppState>,
    project_ids: Vec<String>,
    include_global: bool,
) -> Result<Vec<DraftListItem>> {
    let projects = active_projects(&state)?;
    let selected: HashSet<&str> = project_ids.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for project in projects
        .iter()
        .filter(|project| selected.contains(project.id.as_str()))
    {
        for draft in skills::drafts_project(&project.path) {
            out.push(DraftListItem {
                draft,
                project_id: Some(project.id.clone()),
                project_name: Some(project.name.clone()),
            });
        }
    }
    if include_global {
        for draft in skills::drafts_global(&state.skills_root()) {
            out.push(DraftListItem {
                draft,
                project_id: None,
                project_name: None,
            });
        }
    }
    // 跨项目统一按创建时间倒序：待审核那一栏是「最近的草稿」列表。
    out.sort_by(|a, b| b.draft.created_at.cmp(&a.draft.created_at));
    Ok(out)
}

/// 读一条草稿。
#[tauri::command]
pub async fn read_skill_draft(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<skills::DraftDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::read_draft(&roots, origin, &name).map_err(KivaiError::Msg)
}

/// 用户手动保存草稿：改描述/正文，也可改名、换作用域。采纳前不影响生效技能。
#[tauri::command]
pub async fn save_skill_draft(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    description: String,
    body: String,
    new_name: Option<String>,
    target_scope: Option<Scope>,
    target_project_id: Option<String>,
) -> Result<skills::DraftDetail> {
    check_scope(scope, origin)?;
    let source = project_roots(&state, project_id.as_deref())?;
    let (target, target_origin) = save_target(
        &state,
        project_id.as_deref(),
        scope,
        target_scope,
        target_project_id,
    )?;
    let new_name = new_name.unwrap_or_else(|| name.clone());
    let new_name = new_name.trim().to_string();
    skills::save_draft_edited(
        &source,
        origin,
        &name,
        &new_name,
        &target,
        target_origin,
        &description,
        &body,
    )
    .map_err(KivaiError::Msg)
}

/// 采纳草稿。目标已存在时先归档旧版。
#[tauri::command]
pub async fn accept_skill_draft(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::accept_draft(&roots, origin, &name).map_err(KivaiError::Msg)
}

/// 弃用草稿。草稿是模型产物，直接删掉。
#[tauri::command]
pub async fn discard_skill_draft(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<()> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    skills::discard_draft(&roots, origin, &name).map_err(KivaiError::Msg)
}

// ── 自动化：自动沉淀 + 技能维护 ─────────────────────────────

/// 「技能」左栏「自动化」那一块需要的全部数据。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillAutomation {
    pub review: ReviewSettings,
    /// 最近一次实际评审的结果（设置是全局的，所以它也不分会话）。
    pub review_status: ReviewStatus,
    pub curator: CuratorSettings,
    /// 提示词「可用技能」索引的参数（条数上限）。
    pub index: IndexSettings,
    pub status: CuratorStatus,
    pub archived: Vec<ArchivedSkill>,
}

/// 读两块设置 + 当前范围的技能维护状态和归档记录。
#[tauri::command]
pub async fn get_skill_automation(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<SkillAutomation> {
    let roots = session_roots(&state, session_id.as_deref())?;
    let (review, review_status, curator_settings, index) = state.with_db(|conn| {
        Ok((
            skill_review::settings(conn),
            skill_review::status(conn),
            curator::settings(conn),
            skill_index::settings(conn),
        ))
    })?;
    let status = state.with_db(|conn| Ok(curator::status(conn, &roots)))?;
    Ok(SkillAutomation {
        review,
        review_status,
        curator: curator_settings,
        index,
        status,
        archived: curator::archived(&roots),
    })
}

/// 存「自动沉淀」的参数。越界值在后端再收一次。
#[tauri::command]
pub async fn set_skill_review_settings(
    state: State<'_, AppState>,
    settings: ReviewSettings,
) -> Result<ReviewSettings> {
    state.with_db(|conn| skill_review::set_settings(conn, settings))
}

/// 存提示词索引的参数。
#[tauri::command]
pub async fn set_skill_index_settings(
    state: State<'_, AppState>,
    settings: IndexSettings,
) -> Result<IndexSettings> {
    state.with_db(|conn| skill_index::set_settings(conn, settings))
}

/// 「测试评审模型」的结果。失败也走 `Ok`，界面按 `ok` 决定红还是绿——
/// 那是用户点的一次探测，不是命令本身出错。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewModelProbe {
    pub ok: bool,
    pub detail: String,
    pub model: String,
}

/// 用和后台评审同一段提示词问一次模型，验证它能按格式返回 JSON。
///
/// 没指定接入点时跟随 `session_id` 那个会话的模型；两者都没有就明确报错，
/// 不替用户猜一个。
#[tauri::command]
pub async fn test_skill_review_model(
    state: State<'_, AppState>,
    session_id: Option<String>,
    endpoint_id: Option<String>,
    model: Option<String>,
) -> Result<ReviewModelProbe> {
    let configured = endpoint_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .zip(model.as_deref().map(str::trim).filter(|v| !v.is_empty()));
    let (protocol, base_url, api_key, model) = match configured {
        Some((id, model)) => {
            let (protocol, base_url, api_key) =
                state.with_db(|conn| crate::turn::endpoint_creds(conn, id))?;
            (protocol, base_url, api_key, model.to_string())
        }
        None => {
            let session_id = session_id
                .filter(|id| !id.is_empty())
                .ok_or_else(|| KivaiError::Msg("没有会话可跟随；先指定评审接入点和模型再测试。".into()))?;
            state.with_db(|conn| {
                let session = crate::db::get_session(conn, &session_id)?
                    .ok_or_else(|| KivaiError::Msg("这个会话不见了，可能已被删除。".into()))?;
                let endpoint_id = session
                    .endpoint_id
                    .ok_or_else(|| KivaiError::Msg("这个会话还没有选模型。".into()))?;
                let model = session
                    .model
                    .ok_or_else(|| KivaiError::Msg("这个会话还没有选模型。".into()))?;
                let (protocol, base_url, api_key) =
                    crate::turn::endpoint_creds(conn, &endpoint_id)?;
                Ok((protocol, base_url, api_key, model))
            })?
        }
    };

    let started = std::time::Instant::now();
    let raw = match crate::provider::complete_with(
        &state.http,
        protocol,
        &base_url,
        crate::turn::opt_key(&api_key),
        &model,
        &skill_review::probe_messages(),
        crate::provider::CompleteOptions {
            think_off: true,
            max_tokens: Some(800),
            context_window: None,
        },
        None,
    )
    .await
    {
        Ok(raw) => raw,
        Err(error) => {
            return Ok(ReviewModelProbe {
                ok: false,
                detail: format!("调用失败：{error}"),
                model,
            });
        }
    };
    let elapsed = started.elapsed().as_millis();

    Ok(match skill_review::reply_shape(&raw) {
        Ok(_) => ReviewModelProbe {
            ok: true,
            detail: format!("模型按评审格式返回了 JSON（{elapsed} 毫秒）。"),
            model,
        },
        Err(()) => ReviewModelProbe {
            ok: false,
            detail: format!(
                "调用成功，但返回的不是评审要求的 JSON：{}",
                raw.chars().take(160).collect::<String>()
            ),
            model,
        },
    })
}

/// 存「技能维护」的参数。
#[tauri::command]
pub async fn set_skill_curator_settings(
    state: State<'_, AppState>,
    settings: CuratorSettings,
) -> Result<CuratorSettings> {
    state.with_db(|conn| curator::set_settings(conn, settings))
}

/// 手动跑一次技能维护。总开关关着也能跑（这是用户当场点的动作）。
#[tauri::command]
pub async fn run_skill_curator(state: State<'_, AppState>) -> Result<CuratorReport> {
    curator::run(&state.db, &state.skills_root()).map_err(KivaiError::Msg)
}

/// 固定 / 锁定一条技能。用户自己的动作，不受锁定限制。
#[tauri::command]
pub async fn set_skill_flags(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    pinned: bool,
    locked: bool,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    skills::require_managed(&roots, origin, &entry.dir_name).map_err(KivaiError::Msg)?;
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| KivaiError::Msg("没有项目目录。".to_string()))?;
    skill_state::set_flags(&root, &entry.dir_name, Some(pinned), Some(locked))
        .map_err(KivaiError::Msg)?;
    skills::bump_generation();
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    skills::read_detail(&entry).map_err(KivaiError::Msg)
}

/// 打开 / 关掉一条技能（2026-11-23）。只对托管技能有效。
///
/// 停用只是把 `.state` 里的开关关掉：技能目录、使用账本都不动；模型那边
/// 立刻看不到它，提示词索引也不再有这一条。
#[tauri::command]
pub async fn set_skill_enabled(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    enabled: bool,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    // 未托管的 `.agents` 技能连状态文件都不该有，也就没有启停这回事。
    skills::require_managed(&roots, origin, &entry.dir_name).map_err(KivaiError::Msg)?;
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| KivaiError::Msg("没有项目目录。".to_string()))?;
    skill_state::set_enabled(&root, &entry.dir_name, enabled).map_err(KivaiError::Msg)?;
    skills::bump_generation();
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    skills::read_detail(&entry).map_err(KivaiError::Msg)
}

/// 在资源管理器里**定位**一条技能（或归档）的目录：打开它的上一级，并选中这个
/// 目录本身。用户点出来的动作。
///
/// 不是把技能目录直接打开（`shell_open`）：那样进来就是技能目录内部，用户还得
/// 自己退一层才看得到它叫什么、旁边还有哪些技能（用户 2026-11-23 定）。
async fn reveal_folder(dir: PathBuf) -> Result<()> {
    if !dir.is_dir() {
        return fail("这个技能目录已经不在了。");
    }
    tokio::task::spawn_blocking(move || reveal_in_explorer(&dir))
        .await
        .map_err(|e| KivaiError::Msg(format!("定位文件夹时出错：{e}")))?
        .map_err(KivaiError::Msg)
}

/// `explorer /select,<路径>`：打开路径的上一级并选中它。
///
/// `/select,` 和路径要按 `explorer` 认得的样子拼成一整段命令行。用 `raw_arg`
/// 原样追加、不交给 `Command` 的引号规则：它会把带引号/空格的参数再包一层，
/// 而 `explorer` 不按 `CommandLineToArgvW` 那套解析，包完就可能选不中。
/// Windows 文件名里不可能有 `"`，拼引号安全。`explorer.exe` 即使成功也常返回
/// 非 0，这里只 `spawn`、不看退出码。
#[cfg(windows)]
fn reveal_in_explorer(dir: &Path) -> std::result::Result<(), String> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", dir.display()))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动资源管理器失败：{e}"))
}

/// 非 Windows 没有 `/select`，退回到打开目录本身。
#[cfg(not(windows))]
fn reveal_in_explorer(dir: &Path) -> std::result::Result<(), String> {
    crate::deep::tools::opener::shell_open(dir)
}

/// 导入技能的落地目录：项目 `.kivai/skills`，全局 `skills/`。
///
/// `.agents/skills` 是项目自带的资产，不往里写（用户 2026-11-23 定）。
fn import_target_root(state: &AppState, project_id: Option<&str>) -> Result<PathBuf> {
    let project = project_id.filter(|id| !id.is_empty());
    let roots = project_roots(state, project)?;
    let origin = if project.is_some() {
        Origin::Kivai
    } else {
        Origin::Global
    };
    roots
        .origin_dir(origin)
        .ok_or_else(|| KivaiError::Msg("没有可导入的技能目录。".to_string()))
}

/// 看技能来源（文件夹或 zip）：列出技能、标出同名冲突。不写任何东西。
#[tauri::command]
pub async fn inspect_skill_import(
    state: State<'_, AppState>,
    project_id: Option<String>,
    source: String,
) -> Result<skill_import::Inspection> {
    let target = import_target_root(&state, project_id.as_deref())?;
    let source = PathBuf::from(source);
    tokio::task::spawn_blocking(move || skill_import::inspect(&target, &source))
        .await
        .map_err(|error| KivaiError::Msg(format!("读取技能来源失败：{error}")))?
        .map_err(KivaiError::Msg)
}

/// 按用户在确认页里的逐条选择导入技能。
#[tauri::command]
pub async fn import_skills(
    state: State<'_, AppState>,
    project_id: Option<String>,
    source: String,
    picks: Vec<skill_import::Pick>,
) -> Result<skill_import::ImportReport> {
    let target = import_target_root(&state, project_id.as_deref())?;
    let source = PathBuf::from(source);
    tokio::task::spawn_blocking(move || skill_import::import(&target, &source, &picks))
        .await
        .map_err(|error| KivaiError::Msg(format!("导入技能失败：{error}")))?
        .map_err(KivaiError::Msg)
}

/// 左栏 `··· → 打开文件夹`：在资源管理器里选中在用技能的目录。
#[tauri::command]
pub async fn reveal_skill_folder(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
) -> Result<()> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    reveal_folder(entry.dir).await
}

/// 左栏 `··· → 打开文件夹`（归档分区）：在资源管理器里选中 `.archive/<原名>-<时间>` 那个目录。
#[tauri::command]
pub async fn reveal_archived_skill_folder(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    archive_name: String,
) -> Result<()> {
    check_scope(scope, origin)?;
    let roots = project_roots(&state, project_id.as_deref())?;
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| KivaiError::Msg("没有项目目录，不能定位项目技能。".to_string()))?;
    let item = curator::archived_in(origin, &root)
        .into_iter()
        .find(|item| item.archive_name == archive_name)
        .ok_or_else(|| KivaiError::Msg("这条归档已经不在了。".to_string()))?;
    reveal_folder(PathBuf::from(item.path)).await
}

/// 项目自带技能（`.agents`）逐条交给 Kivai 维护 / 收回。
///
/// 只对 `.agents` 有意义：`.kivai` 和全局本来就归 Kivai 管。打开之后这条技能
/// 才会进技能维护、后台评审和编辑器的写盘范围；关掉就退回只读。
#[tauri::command]
pub async fn set_skill_managed(
    state: State<'_, AppState>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    name: String,
    managed: bool,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    if !origin.is_external() {
        return fail("只有项目自带的 .agents 技能需要设置是否交给 Kivai 维护。");
    }
    let roots = project_roots(&state, project_id.as_deref())?;
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    let root = roots
        .origin_dir(origin)
        .ok_or_else(|| KivaiError::Msg("没有项目目录。".to_string()))?;
    skill_state::set_managed(&root, &entry.dir_name, managed)
        .map_err(KivaiError::Msg)?;
    skills::bump_generation();
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &name)
        .ok_or_else(|| KivaiError::Msg(format!("没有叫「{name}」的技能。")))?;
    skills::read_detail(&entry).map_err(KivaiError::Msg)
}

/// 把一条归档恢复回来。目标位置已经有同名技能时拒绝，不覆盖。
///
/// 两个来源：自动化面板按当前会话（`session_id`），左栏「归档技能」按项目
/// （`project_id`）。给了 `project_id` 就按项目解析，否则跟会话走。
#[tauri::command]
pub async fn restore_archived_skill(
    state: State<'_, AppState>,
    session_id: Option<String>,
    project_id: Option<String>,
    scope: Scope,
    origin: Origin,
    archive_name: String,
) -> Result<skills::SkillDetail> {
    check_scope(scope, origin)?;
    let roots = if project_id.is_some() {
        project_roots(&state, project_id.as_deref())?
    } else {
        session_roots(&state, session_id.as_deref())?
    };
    let dir_name = curator::restore(&roots, origin, &archive_name).map_err(KivaiError::Msg)?;
    let entries = skills::scan(&roots);
    let entry = skills::find_exact(&entries, origin, &dir_name)
        .ok_or_else(|| KivaiError::Msg(format!("「{dir_name}」恢复回来了，但读不到它。")))?;
    skills::read_detail(&entry).map_err(KivaiError::Msg)
}
