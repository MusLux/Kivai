//! 深度AI 的命令层。
//!
//! 这个文件是**基础功能里唯一知道深度AI 存在的地方**之一（另一处是 `lib.rs`
//! 的命令注册）。`crate::commands` 一个字都不知道 deep——这是那条单向依赖的
//! 具体样子：以后 deep 拆成独立 crate 时，`lib.rs` 那几行一搬就完了。
//!
//! ## 为什么三个设置命令都回同一份 `DeepState`
//!
//! 设置面板改一个开关，要跟着变的可能不止一处（开关、工作目录是否可用、哪些模型
//! 不支持）。让每个写命令都回**改完之后**的完整状态，前端就不需要「改一下、
//! 再查一下」——那种两步写法在并发下会显示出中间态。
//!
//! ## `send_message_deep` 和基础对话的关系
//!
//! 它不是 [`crate::commands::send_message`] 的包装，是**平行的一条**：
//! 开头（读凭据、落用户消息、命名会话、读历史、读记忆）走同一个
//! [`crate::turn::prepare`]，结尾（落库、整理记忆）也尽量共用，中间那一段完全不同
//! ——一次 HTTP 请求 vs 一个会一直跑下去的 agent 循环。硬塞进同一条命令的话，
//! 两个前端的差别（一个收工具事件、一个只收文本）会互相牵制。
//!
//! ## 「问用户」这一半在这儿
//!
//! 确认闸门被切成两半：**问什么**在 [`super::confirm`]（和前端无关，能离线测），
//! **怎么问**在本文件（[`FrontendConfirmer`]：推 `ToolConfirm` 事件、等
//! [`confirm_tool`] 命令回来）。分界线就是「要不要碰前端」——agent 循环那一侧因此
//! 仍然可以在没有 app 的情况下跑完一整条路。

use super::checkpoints::{CheckpointInfo, Preview as CheckpointPreview};
use super::confirm::{Ask, Confirmer, FullOnlyConfirmer, GrantKey, RoundGrant};
use super::gate::{self, Access};
use super::mcp::pool::McpReport;
use super::output::OutputBuffer;
use super::registry::ToolSet;
use super::supervisor::run::{ParentAvailability, SubagentRuntime};
use super::supervisor::{self, defs as subagent_defs};
use super::{agent, dream, extension, flush, launch, mcp, project, settings, skill_review};
use crate::commands::{record_organize_skipped, spawn_organize};
use crate::db;
use crate::domain::{
    EmbeddingEndpoint, EndpointKind, MemoryStatusInfo, MessageSegment, Protocol, Session,
    StreamEvent,
};
use crate::error::{FailureKind, Result, fail};
use crate::permission::PermissionMode;
use crate::provider;
use crate::state::{AppState, Verdict};
use crate::turn;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::{Emitter, Manager, State};
use tokio_util::sync::CancellationToken;

/// 把 [`super::checkpoints`] 接到 agent 循环那道口子上。
///
/// 循环那一层不认「检查点存在哪个目录」——它只认 [`agent::CheckpointSink`]。
/// 这一层（深度AI 的命令层）知道数据目录在哪儿，所以由它实现。
struct DeepCheckpoints {
    root: std::path::PathBuf,
}

impl agent::CheckpointSink for DeepCheckpoints {
    fn snapshot(
        &self,
        workspace: &crate::workspace::Workspace,
        call_id: &str,
        tool: &str,
    ) -> std::result::Result<(), String> {
        super::checkpoints::snapshot(&self.root, workspace, call_id, tool).map(|_| ())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepState {
    /// 深度能力开不开。前端据此决定显不显示相关 UI。
    pub enabled: bool,
    /// 设置里存着的那个工作目录。`None` = 没设（**不是错误**，是一种正常状态：
    /// 没设的时候文件工具直接不可用，见 `deep::settings` 的说明）。
    ///
    /// ⚠️ **`enabled` 为假时这里恒为 `None`**，哪怕用户设过：关着的时候连读都不读
    /// （理由在 [`snapshot`] 里）。界面那边这一行只在开着时渲染，所以看不到假值。
    pub workspace: Option<String>,
    /// 上面那个路径**现在**还打得开吗。开着的时候才有意义，关着时恒为 `false`。
    ///
    /// 和 `workspace` 分开是因为这两种情形要分开显示：没有工作目录 → 提示用户去设；
    /// 设了但打不开 → 提示「你设的 X 现在打不开，检查一下是不是被删了/移走了」。
    /// 合成一个可空字段的话，界面只能显示「没设」，而用户明明设过。
    pub workspace_ok: bool,
    /// 已知不支持工具调用的模型，**已经翻成给人看的「接入点名 · 模型名」**。
    ///
    /// 内部存的是 `endpoint_id/model`（见 `AppState::mark_unsupported`），翻名字
    /// 放在这里做，因为只有这一层能读库查到接入点的名字。
    pub unsupported_models: Vec<String>,
    /// 做梦开不开。默认开，但只有深度AI 总开关也开着才有意义——两件事分开显示，
    /// 界面上才说得清「做梦开着，但深度AI 关着的时候什么都不会发生」。
    pub dreaming: bool,
    /// MCP 的配置文件在哪（`数据目录/mcp.json`）。
    ///
    /// 只报**路径**，不报内容：增删改服务器在「扩展 → 工具 → 开元工具 → MCP」的窗口里，
    /// 设置里只留一行指路。报路径不属于「读深度AI 的内容」，所以关着时也给。
    pub mcp_config_path: String,
    /// 当前**生效**的三档权限（仅可查看 / 默认权限 / 完全权限）。
    ///
    /// 报的是生效值而不是库里存的值：完全权限要求深度AI 开着，关着时这里会是
    /// `default`，界面因此不会显示一个其实不生效的「完全权限」。要改它只有一个入口
    /// ——用户在选择器里手动选，后端不替用户升级。
    pub permission_mode: crate::permission::PermissionMode,
    /// 工具按需加载的档位（`off` / `auto` / `on`）。默认 `auto`。
    pub tool_loading: crate::tools::catalog::ToolLoading,
    /// 会话并行开关（库里存的值）。深度AI 关着时界面不渲染这一项，值仍保留。
    pub parallel_enabled: bool,
    /// 会话并行上限（库里存的值，2–8）。关闭时后端按 1 处理，但这里仍报原值，
    /// 用户重新打开后按原值生效。
    pub parallel_limit: usize,
}

/// 读一份当前状态。这个函数**不碰锁以外的东西**，是设置类命令共用的收尾。
fn snapshot(state: &AppState) -> Result<DeepState> {
    let keys = state.unsupported_models();

    let (
        enabled,
        workspace,
        workspace_ok,
        dreaming,
        unsupported_models,
        permission_mode,
        tool_loading,
        parallel_enabled,
        parallel_limit,
    ) = state.with_db(|conn| {
            // `enabled` 是深度AI 总开关（项目、深度记忆、做梦、扩展），
            // `workspace` / `workspace_ok` 是**基础功能**的工作目录，两者互不隶属。
            // 2026-10-28 用户把工作目录连同本机工具挪出了深度AI，所以这里不再用
            // 开关去决定报不报目录——开关关着时照样报，界面上通用设置里要显示它。
            //
            // 设置面板传 `None`，所以永远不会拿到 `Access::Off`（那一档只属于
            // 项目会话）。这里仍保留分支，是为了 compile 时提醒：真出现 `Off` 说明
            // 门禁的语义又变了，别默默把它当成「没设目录」。
            let (workspace, workspace_ok) = match gate::check(conn, None)? {
                Access::Off | Access::NoWorkspace => (None, false),
                // 报**设置里那个原始路径**，界面上要显示的是用户自己输入过的那一个
                // （「你设的 X 现在打不开」——换成规范化后的形状，他会对不上）
                Access::Broken { path, .. } => (Some(path), false),
                Access::Ready(ws) => (Some(super::paths::display(ws.root())), true),
            };

            // 同一个读事务里取开关和权限：分成两次读的话，中间正好关掉深度AI 时
            // 会报出一个「深度AI 关着、权限却是完全」的组合。
            let enabled = super::enabled(conn);
            Ok((
                enabled,
                workspace,
                workspace_ok,
                settings::dreaming_enabled(conn),
                keys.iter().map(|k| display_key(conn, k)).collect::<Vec<_>>(),
                crate::permission::load(conn).effective(enabled),
                settings::tool_loading(conn),
                settings::parallel_enabled_raw(conn),
                settings::parallel_limit_raw(conn),
            ))
        })?;

    let mcp_path = mcp::config::path(&state.db_path);

    Ok(DeepState {
        enabled,
        workspace,
        workspace_ok,
        dreaming,
        unsupported_models,
        mcp_config_path: mcp_path.to_string_lossy().to_string(),
        permission_mode,
        tool_loading,
        parallel_enabled,
        parallel_limit,
    })
}

/// 把 `endpoint_id/model` 翻成「接入点名 · 模型名」。
///
/// 接入点被删掉时只剩模型名——那句提示（「这个模型不支持工具调用」）照样成立，
/// 只是不知道是哪家的了。这种情况下**不能整条丢掉**：用户刚在一个接入点上踩到的
/// 坑，不该因为他顺手把那个接入点删了就凭空消失。
fn display_key(conn: &Connection, key: &str) -> String {
    let Some((id, model)) = key.split_once('/') else {
        return key.to_string();
    };
    match db::get_endpoint(conn, id) {
        Ok(Some(row)) => format!("{} · {model}", row.to_public().label),
        _ => model.to_string(),
    }
}

#[tauri::command]
pub async fn get_deep_state(state: State<'_, AppState>) -> Result<DeepState> {
    snapshot(&state)
}

/// 打开深度能力/做梦开关时的「接上队列」：先把攒着的操作标记 flush 完，
/// 再排一次做梦。
///
/// 为什么必须串起来：手动编辑的日常记忆不是操作标记，`flush` 不处理它；
/// 而做梦又要等 `flush` 把标记落完再跑，免得两边同时改深度层。整个链放进
/// 后台任务，设置命令本身不等网络。
fn catch_up_after_enable(db: Arc<Mutex<Connection>>, http: reqwest::Client) {
    tauri::async_runtime::spawn(async move {
        flush::flush_and_report(&db, &http).await;
        dream::spawn_if_enabled(db, http);
    });
}

#[tauri::command]
pub async fn set_deep_enabled(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<DeepState> {
    state.with_db(|conn| {
        settings::set_enabled(conn, enabled)?;
        // 完全权限以深度AI 为前提。关开关的**同一次写库**里把它降回默认权限，
        // 否则库里会留下一个「深度AI 已关、权限还是完全」的状态：下次打开深度AI
        // 时它会被原样恢复，等于用户没重新确认就回到了完全权限。
        //
        // 只在关的时候降：打开深度AI 不替用户升级，完全权限必须再走一次确认框。
        if !enabled && crate::permission::load(conn) == crate::permission::PermissionMode::Full {
            crate::permission::save(conn, crate::permission::PermissionMode::Default)?;
        }
        Ok(())
    })?;
    // 关掉深度AI 不只是下一轮不加载扩展：已经开着的工具窗口、没点完的确认
    // 都要一起收掉。判据和门禁同一处（`settings::enabled`），这里只负责执行。
    if !enabled {
        extension::host::close_all(&app, &state);
    } else {
        // 封存期间可能攒着上一轮就落下的操作标记和手动编辑，打开总开关就该接上。
        // 做梦关着时 `flush_marks` 自己会闸住，不会越权写深度层。
        catch_up_after_enable(state.db.clone(), state.http.clone());
    }
    // 可见工具集合可能整个变了，加载过的组不能跨配置沿用。
    state.clear_tool_activation();
    // 并行上限依赖深度AI 总开关：关掉后生效值降回 1，但**不打断**已在跑的轮次。
    state.sync_turn_limit()?;
    snapshot(&state)
}

/// 切换三档权限（仅可查看 / 默认权限 / 完全权限）。
///
/// 全局设置，不是会话属性：写进 `meta` 表，重启和开新会话都保持，只有用户手动
/// 再选才会变。完全权限必须先打开深度AI——检查和写入在**同一个读事务**里，
/// 免得和 `set_deep_enabled(false)` 的降级交错。
#[tauri::command]
pub async fn set_permission_mode(
    state: State<'_, AppState>,
    mode: crate::permission::PermissionMode,
) -> Result<DeepState> {
    state.with_db(|conn| {
        if mode == crate::permission::PermissionMode::Full && !super::enabled(conn) {
            return fail("完全权限需要先打开深度AI。");
        }
        crate::permission::save(conn, mode)
    })?;
    // 权限档决定哪些工具 eligible，加载过的组按新的集合重新算。
    state.clear_tool_activation();
    snapshot(&state)
}

/// 设工作目录。`None` / 空串 = 清掉。
///
/// **当场校验**：路径打错了在这一步就报出来，而不是等到第一句对话时变成
/// 「AI 说它看不到任何文件」。校验放在 `settings::set_workspace` 里。
#[tauri::command]
pub async fn set_workspace(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
) -> Result<DeepState> {
    state.with_db(|conn| settings::set_workspace(conn, path.as_deref()))?;
    // 工作目录换了，扩展仍然全局可见；但开着的工具窗口和待确认项绑着旧的数据边界，
    // 一起收掉，用户从新的管理器里重开。
    extension::host::close_all(&app, &state);
    // 本机工具整组可能消失，加载状态一起清。
    state.clear_tool_activation();
    snapshot(&state)
}

/// 检查点所在的数据目录（和 `backups/` 同级）。
fn checkpoints_root(state: &AppState) -> Result<std::path::PathBuf> {
    state
        .db_path
        .parent()
        .map(|d| d.join("checkpoints"))
        .ok_or_else(|| crate::error::KivaiError::Msg("找不到 Kivai 的数据目录。".into()))
}

/// 回滚列表/预览要用的工作目录。**和发消息走同一道门禁**（同一个会话 → 同一个目录），
/// 所以项目会话在深度AI 关着时这里同样拿不到。
fn checkpoint_workspace(
    state: &AppState,
    session_id: &str,
) -> Result<(String, crate::workspace::Workspace)> {
    let access = state.with_db(|conn| gate::check(conn, Some(session_id)))?;
    // 分组键要在把 `Access` 拆开之前算：回滚和发消息抢的就是这一把锁。
    let group = gate::group_key(&access);
    match access {
        Access::Ready(ws) => Ok((group, ws)),
        Access::NoWorkspace => fail("这个会话没有工作目录，所以没有检查点。"),
        Access::Off => fail("这个会话在项目里，深度AI 关着时不能回滚它的文件。"),
        Access::Broken { path, source } => {
            let where_ = match source {
                gate::WorkspaceSource::Setting => "设置 → 通用设置",
                gate::WorkspaceSource::Project => "项目行的「修改目录」",
            };
            fail(format!(
                "工作目录「{path}」现在打不开，先去{where_}里检查一下。"
            ))
        }
    }
}

/// 这条消息里那几次工具调用各自留下的检查点（**从新到旧**）。
///
/// `callIds` 为空时返回这个工作目录的全部检查点；界面按消息里的工具调用 id 过滤，
/// 所以正常情况下它只回这一条消息相关的几份。
#[tauri::command]
pub async fn list_checkpoints(
    state: State<'_, AppState>,
    session_id: String,
    call_ids: Vec<String>,
) -> Result<Vec<CheckpointInfo>> {
    let (_group, ws) = checkpoint_workspace(&state, &session_id)?;
    let root = checkpoints_root(&state)?;
    let mut all = super::checkpoints::list(&root, &ws);
    if !call_ids.is_empty() {
        let want: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
        all.retain(|c| want.contains(c.call_id.as_str()));
    }
    Ok(all)
}

/// 回滚到某一份检查点会做什么：新建/覆盖/删除哪些文件、有没有回滚不了的东西。
#[tauri::command]
pub async fn preview_checkpoint(
    state: State<'_, AppState>,
    session_id: String,
    id: String,
) -> Result<CheckpointPreview> {
    let (_group, ws) = checkpoint_workspace(&state, &session_id)?;
    let root = checkpoints_root(&state)?;
    super::checkpoints::preview(&root, &ws, &id).map_err(crate::error::KivaiError::Msg)
}

/// 真正回滚。和发消息抢**同一个工作目录的锁**：同一时刻只能有一边在动这个目录。
///
/// 拿不到锁就明说「正有一轮在跑」，不排队——回滚是用户看着界面点的，排到后面
/// 他还以为点失败了。
#[tauri::command]
pub async fn restore_checkpoint(
    state: State<'_, AppState>,
    session_id: String,
    id: String,
) -> Result<String> {
    let (group, ws) = checkpoint_workspace(&state, &session_id)?;
    let Some(_slot) = state.try_turn_slot(&group) else {
        return fail("这个工作目录正有一轮对话在跑，等它结束再回滚。");
    };
    let root = checkpoints_root(&state)?;
    let joined = tokio::task::spawn_blocking(move || {
        super::checkpoints::restore(&root, &ws, &id)
    })
    .await
    .map_err(|e| crate::error::KivaiError::Msg(format!("回滚任务失败：{e}")))?;
    joined.map_err(crate::error::KivaiError::Msg)
}

/// 做梦开关。关掉只是不再**新做**梦，已经沉淀到深度记忆里的东西一条都不动
/// ——「关掉它」和「回滚它」是两回事，而用户明确不要回滚。
#[tauri::command]
pub async fn set_dreaming(state: State<'_, AppState>, enabled: bool) -> Result<DeepState> {
    state.with_db(|conn| settings::set_dreaming_enabled(conn, enabled))?;
    // 做梦关着时标记和手动编辑只进队列、不写深度层。打开这一下就是「把攒着的
    // 处理掉」的时刻，不必等下一轮对话。flush 完再排做梦：手动编辑走的是做梦。
    if enabled {
        catch_up_after_enable(state.db.clone(), state.http.clone());
    }
    snapshot(&state)
}

/// 工具按需加载的档位。
///
/// 改档位本身不改任何权限，只改「请求里带不带全部工具声明」。已经加载的组
/// 会在下一轮 `prepare` 时按新档位重新判断（换档会清空）。
#[tauri::command]
pub async fn set_tool_loading(
    state: State<'_, AppState>,
    mode: crate::tools::catalog::ToolLoading,
) -> Result<DeepState> {
    state.with_db(|conn| settings::set_tool_loading(conn, mode))?;
    state.clear_tool_activation();
    snapshot(&state)
}

/// 会话并行开关和上限。
///
/// 生效值只在 `settings::effective_parallel_limit` 一处算：深度AI 关着或开关
/// 关着恒为 1。这里改完立刻同步到运行中的 [`AppState::turn_limiter`]——
/// **调低不打断已在跑的轮次**，只限制新轮次进场。
#[tauri::command]
pub async fn set_parallel(
    state: State<'_, AppState>,
    enabled: bool,
    limit: usize,
) -> Result<DeepState> {
    state.with_db(|conn| settings::set_parallel(conn, enabled, limit))?;
    state.sync_turn_limit()?;
    snapshot(&state)
}

// ──────────── Embedding 接入点 ────────────
//
// 和聊天接入点分两张表：embedding 的模型必须跟接入点走（向量维度和模型绑定），
// 而聊天接入点的模型是按会话选的。Key 一律 DPAPI 加密，明文只在这里存在一瞬间。

/// 当前 embedding 配置。**永远不带明文 Key**，只告诉界面「存过没存过」。
#[tauri::command]
pub async fn get_embedding_endpoint(
    state: State<'_, AppState>,
) -> Result<Option<EmbeddingEndpoint>> {
    state.with_db(crate::embedding::public)
}

/// 读 embedding 服务上现有的模型名。地址 / Key 的回落规则和保存一致：
/// 没重填 Key 时沿用已经存过的那一个。
///
/// 这一步只证明「地址连得上、能列出模型」，不代表列表里的每个模型都能做
/// embedding；保存时仍会真的算一条向量来验证选中的模型。
#[tauri::command]
pub async fn list_embedding_models(
    state: State<'_, AppState>,
    base_url: String,
    api_key: Option<String>,
) -> Result<Vec<crate::domain::ModelInfo>> {
    let base_url = provider::normalize_base(&base_url);
    if base_url.is_empty() {
        return fail("请先填 embedding 地址。");
    }
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return fail("地址要以 http:// 或 https:// 开头。");
    }

    let key = match api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => Some(k.to_string()),
        None => state
            .with_db(crate::embedding::resolve)
            .ok()
            .flatten()
            .map(|rt| rt.api_key)
            .filter(|k| !k.trim().is_empty()),
    };

    // `probe` 先试 Ollama 的 `/api/tags`，再试 OpenAI 兼容的 `/v1/models`，
    // 和聊天接入点、embedding 保存走的是同一条探测顺序。
    let probe = provider::probe(&state.http, &base_url, key.as_deref()).await?;
    Ok(probe.models)
}

/// 保存 embedding 接入点。保存前**真的算一条向量**：模型名写错、服务商不提供
/// embedding、维度对不上，都在这一步报出来，而不是等做梦时一条条失败。
///
/// `api_key` 三种取值和聊天接入点一致：`None` 不改、`Some("")` 清空、
/// `Some(k)` 设为 k。
#[tauri::command]
pub async fn save_embedding_endpoint(
    state: State<'_, AppState>,
    kind: EndpointKind,
    label: String,
    base_url: String,
    model: String,
    api_key: Option<String>,
) -> Result<EmbeddingEndpoint> {
    // 内置模型没有地址/Key 可填：自检也在本地跑，一条网络请求都不发。
    let (base_url, model, protocol, dim) = if kind == EndpointKind::Builtin {
        let dim = crate::embedding::builtin::probe().await?;
        (
            String::new(),
            crate::embedding::builtin::MODEL_NAME.to_string(),
            Protocol::OpenAi,
            dim,
        )
    } else {
        let base_url = provider::normalize_base(&base_url);
        if base_url.is_empty() {
            return fail("embedding 地址不能为空。");
        }
        let model = model.trim().to_string();
        if model.is_empty() {
            return fail("embedding 模型名不能为空。");
        }

        // 没重填 Key 时沿用已存的那一个——编辑地址/模型不该逼用户再输一遍。
        let probe_key = match api_key.as_deref() {
            Some(k) => Some(k.to_string()),
            None => state
                .with_db(crate::embedding::resolve)
                .ok()
                .flatten()
                .map(|rt| rt.api_key),
        };
        let key_ref = probe_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());

        let (protocol, dim) =
            provider::probe_embedding(&state.http, &base_url, key_ref, &model).await?;
        (base_url, model, protocol, dim)
    };

    let label = if kind == EndpointKind::Builtin {
        "内置（推荐）".to_string()
    } else {
        let l = label.trim();
        if l.is_empty() {
            model.clone()
        } else {
            l.to_string()
        }
    };

    // 加密放在锁外面（DPAPI 很快，但没必要占着数据库锁）。
    let key_enc = if kind == EndpointKind::Builtin {
        // 切到内置之后旧的云端 Key 没用了，顺手清掉——不留一份用不上的密文。
        Some(Vec::new())
    } else {
        match api_key.as_deref() {
            None => None,
            Some(k) if k.trim().is_empty() => Some(Vec::new()),
            Some(k) => Some(crate::dpapi::protect(k)?),
        }
    };

    let existing = state.with_db(db::get_embedding_endpoint)?;
    let id = existing
        .map(|r| r.id)
        .unwrap_or_else(crate::db::new_id);
    let model_key = format!("{model}@{dim}");
    let resume_backfill = state.with_db(|conn| {
        // 配置和向量要一起变。旧向量是派生数据，删掉不会丢正文；留着反而会和
        // 新模型的查询混在一张表里。
        let tx = conn.unchecked_transaction()?;
        db::upsert_embedding_endpoint(
            &tx,
            &id,
            kind,
            &label,
            &base_url,
            protocol,
            &model,
            dim,
            key_enc.as_deref(),
        )?;
        db::delete_all_vectors(&tx)?;
        // 向量刚被删光，所有记忆都要按当前模型重算；召回先按关键词降级。
        db::mark_stale_without_model(&tx, &model_key)?;
        tx.commit()?;
        // 地址/Key 改对了就不用再等上一次失败留下的退避。
        dream::reset_schedule(conn);
        // 保存前刚 probe 成功，旧的「最后一次错误」已经不再是现状。
        crate::embedding::clear_error(conn);
        // 回填因为配置错误中断过的话，这次配置改对了就把后台批次链重新接上，
        // 不必等用户再点一次（按钮在「回填进行中」时是隐藏的）。
        Ok(dream::backfill_started_at(conn).is_some())
    })?;
    if resume_backfill {
        dream::spawn_backfill(state.db.clone(), state.http.clone());
    }

    state
        .with_db(crate::embedding::public)?
        .ok_or_else(|| crate::error::KivaiError::Msg("embedding 配置没存进去。".into()))
}

#[tauri::command]
pub async fn delete_embedding_endpoint(state: State<'_, AppState>) -> Result<()> {
    state.with_db(|conn| {
        let tx = conn.unchecked_transaction()?;
        db::delete_embedding_endpoint(&tx)?;
        // 回到默认模型：旧模型算出的向量已经不属于当前模型，后台直接清掉，
        // 之后按默认模型重算。正文不动。
        db::delete_all_vectors(&tx)?;
        let builtin_key = format!(
            "{}@{}",
            crate::embedding::builtin::MODEL_NAME,
            crate::embedding::builtin::DIM
        );
        db::mark_stale_without_model(&tx, &builtin_key)?;
        tx.commit()?;
        // 删掉之后会回落到内置模型（文件在的话）。回填标记没必要取消：它照样
        // 能继续消化旧日常记忆，只是换成内置模型在算。只有内置也不可用时，
        // 留着标记只会让界面一直显示「进行中」，而每一批其实都会失败。
        if !crate::embedding::builtin::available() {
            dream::cancel_backfill(conn)?;
        }
        // 配置变了：上一次失败留下的退避和错误提示都不再代表现状。
        dream::reset_schedule(conn);
        crate::embedding::clear_error(conn);
        Ok(())
    })
}

/// 深度记忆的整体状态：待处理条数、回填进度、embedding 配置和最后一次错误。
///
/// 设置页和记忆面板都读它。**不含正文**——深度记忆的内容继续对用户隐藏
/// （2026-10-16 定的），这里只有计数和时间。
fn memory_status(conn: &Connection) -> Result<MemoryStatusInfo> {
    let queued_deep_ops = db::count_queued_marked_daily(conn)?;
    // 入口过滤（2026-11-19）之前攒下的未处理日常归「回填」那一档：它们既不计入
    // 正常做梦的 30 条触发，也不该在「待处理」里一直挂着——用户选的 C 档是
    // 「不自动删、不自动跑，留给手动删除或开始回填」。两个计数必须互补，
    // 否则这批行会在界面上彻底消失。
    let admission_at = db::get_meta(conn, db::DAILY_ADMISSION_SINCE_KEY)?
        .and_then(|s| s.parse::<i64>().ok());
    let pending_daily = db::count_unprocessed_daily_since(conn, admission_at)?;
    let backfill_pending = match admission_at {
        Some(at) => db::count_unprocessed_daily_before(conn, at)?,
        None => 0,
    };
    let deep_total = db::list_deep_memories(conn, false)?.len();
    let deep_active = db::list_deep_memories(conn, true)?.len();
    let ep = db::get_embedding_endpoint(conn)?.map(|r| r.to_public());
    let started = dream::backfill_started_at(conn);
    Ok(MemoryStatusInfo {
        pending_daily,
        queued_deep_ops,
        backfill_pending,
        deep_total,
        deep_active,
        backfill_running: started.is_some(),
        backfill_started_at: started,
        embedding_configured: ep.is_some(),
        embedding_builtin: crate::embedding::using_builtin(conn),
        embedding_builtin_available: crate::embedding::builtin::available(),
        embedding_label: ep.as_ref().map(|e| e.label.clone()),
        embedding_model: ep.as_ref().map(|e| e.model.clone()),
        embedding_dim: ep.as_ref().map(|e| e.dim).unwrap_or(0),
        last_error: crate::embedding::last_error(conn),
        last_dream_success_at: dream::last_success_at(conn),
        last_maintenance_at: dream::last_maintenance_at(conn),
    })
}

#[tauri::command]
pub async fn get_memory_status(state: State<'_, AppState>) -> Result<MemoryStatusInfo> {
    state.with_db(memory_status)
}

/// 开始把存量日常记忆按批回填进深度层。**用户手动点一下才花 embedding 的钱**，
/// 不点就一条都不自动处理。
#[tauri::command]
pub async fn start_memory_backfill(state: State<'_, AppState>) -> Result<MemoryStatusInfo> {
    state.with_db(|conn| dream::start_backfill(conn, db::now_ms()))?;
    // 立刻开始按批消化，并在后台把后续批次串起来；开关、embedding 配置、
    // 单飞和退避仍在 `dream_if_due` / `spawn_backfill` 里把关。
    dream::spawn_backfill(state.db.clone(), state.http.clone());
    state.with_db(memory_status)
}

// ──────────── 项目 ────────────
//
// 项目属于深度AI：开关关着的时候，项目名、目录、归档记录都是深度AI 的内容，
// **一条都不读**。列表命令返回空（不报错，界面本来也不该调它），写命令直接拒。
// 门禁在哪里、怎么按项目目录解析，见 `deep::project` 和 `deep::gate`。

pub(super) fn require_enabled(conn: &Connection) -> Result<()> {
    if super::enabled(conn) {
        Ok(())
    } else {
        fail("深度AI 没开。去「设置 → 深度设置」里打开它。")
    }
}

#[tauri::command]
pub async fn list_projects(state: State<'_, AppState>) -> Result<Vec<project::Project>> {
    state.with_db(|conn| {
        if !super::enabled(conn) {
            return Ok(Vec::new());
        }
        project::list(conn, false)
    })
}

#[tauri::command]
pub async fn list_archived_projects(
    state: State<'_, AppState>,
) -> Result<Vec<project::Project>> {
    state.with_db(|conn| {
        if !super::enabled(conn) {
            return Ok(Vec::new());
        }
        project::list(conn, true)
    })
}

/// 项目栏展开一个项目时读它的会话记录。**归档项目是只读的**，这里只读不写。
#[tauri::command]
pub async fn list_project_sessions(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<Session>> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::sessions(conn, &project_id)
    })
}

#[tauri::command]
pub async fn create_project(
    state: State<'_, AppState>,
    name: String,
    path: String,
) -> Result<project::Project> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::create(conn, &name, &path)
    })
}

/// 把一条已有会话挂到在建项目下。
///
/// 输入框「＋ → 项目」建完项目之后走这条：用户正在聊，当前会话就该跟着进新项目，
/// 而不是被换掉。只改归属，消息、模型、标题都不动。
#[tauri::command]
pub async fn attach_session_to_project(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    project_id: String,
) -> Result<()> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::attach_session(conn, &project_id, &session_id)
    })?;
    // 扩展本身是全局的，换项目不会让包出现或消失；但已经开着的工具窗口绑着旧会话
    // 的数据边界，跟工作目录切换同一条规矩：一起收掉。
    extension::host::close_all(&app, &state);
    Ok(())
}

/// 改名只改**项目名**，不动目录；目录由 [`set_project_path`] 单独改。
#[tauri::command]
pub async fn rename_project(
    state: State<'_, AppState>,
    id: String,
    name: String,
) -> Result<()> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::rename(conn, &id, &name)
    })
}

/// 改项目目录。在建项目的所有会话立刻跟着新目录走——它们没各自存路径。
///
/// 子 Agent 的报告目录是派生物，跟着项目目录一起搬（不弹确认）；搬不动只记
/// 日志，绝不拿它拦住改路径。
#[tauri::command]
pub async fn set_project_path(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
    path: String,
) -> Result<()> {
    let (old_root, new_root) = state.with_db(|conn| {
        require_enabled(conn)?;
        let old_root = db::project_root(conn, &id)?;
        project::set_path(conn, &id, &path)?;
        let new_root = db::project_root(conn, &id)?;
        Ok((old_root, new_root))
    })?;
    // 文件操作放在库锁外面：报告目录可能很大（跨盘时是逐文件复制）。
    if let (Some(old_root), Some(new_root)) = (old_root, new_root) {
        let old_root = std::path::Path::new(&old_root);
        let new_root = std::path::Path::new(&new_root);
        crate::subagent_reports::move_project_reports(old_root, new_root);
        // 项目说明判断（state.json）跟着目录走；条目记忆按「换目录就作废」处理，
        // 旧目录的 `memories.json` 直接删，新目录已有的记忆不动。进程内缓存一起作废。
        crate::project_memory::move_project_memory(old_root, new_root);
    }
    // 项目目录换了，扩展本身仍是全局的；但旧窗口里的动作按旧目录执行，
    // 和 `set_workspace` 同一处理：窗口、待确认项一起收掉，用户从管理器重开。
    extension::host::close_all(&app, &state);
    Ok(())
}

#[tauri::command]
pub async fn archive_project(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<()> {
    // 归档之后这个项目是只读的。先看有没有会话正在生成/压缩——有就拒绝，
    // 让用户等它结束，而不是替他把正在跑的一轮砍掉。
    let sessions = state.with_db(|conn| {
        require_enabled(conn)?;
        project::sessions(conn, &id)
    })?;
    if sessions.iter().any(|s| state.turn_cancel(&s.id).is_some()) {
        return fail("这个项目还有会话在生成（或压缩），等它结束再归档。");
    }
    // 后台子 Agent 和自动续聊跑完会往父会话里写通知/消息；归档会话是只读的，
    // 不能让它们归档之后还接着写。
    for session in &sessions {
        state.cancel_subagent_continue(&session.id);
        state.cancel_background_runs(&session.id);
    }
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::archive(conn, &id)
    })?;
    // 归档不影响扩展的可见性（扩展是全局的）；但开着的窗口还绑着这个项目的数据
    // 边界，不能留到归档之后。
    extension::host::close_all(&app, &state);
    Ok(())
}

#[tauri::command]
pub async fn restore_project(state: State<'_, AppState>, id: String) -> Result<()> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::restore(conn, &id)
    })
}

/// 删除：项目 + 它的会话 + 消息一起删。**磁盘文件不动。**
/// 归档项目不能走这里（归档只读，只能恢复）。
#[tauri::command]
pub async fn delete_project(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<()> {
    // 路径和会话要先读：删完库就问不到了。项目删不掉（归档/不存在）时，
    // 后面这些清理一行都不会跑。
    let (root, sessions) = state.with_db(|conn| {
        require_enabled(conn)?;
        // 删不掉的（归档/不见了）在停后台运行之前就拒绝，别让一次失败的删除
        // 顺手把还在跑的东西停掉。
        project::ensure_active(conn, &id)?;
        let root = db::project_root(conn, &id)?;
        let sessions = project::sessions(conn, &id)?;
        Ok((root, sessions))
    })?;
    // **先停后台运行，再删库**（和 `delete_session` 同一个顺序）：反过来的话，
    // 收尾窗口里刚跑完的那条会拿着一个马上就要消失的父会话去写通知。
    // 收尾侧 `background::finish` 也会再确认一次会话还在，这里先停是为了少跑几步。
    for session in &sessions {
        // 会话马上就不在了：正在跑的生成/压缩、自动续聊、后台子 Agent 全停。
        // 卡在确认框上的轮次最多会等五分钟，期间一直占着组锁和全局名额。
        state.abort_generation(&session.id);
        state.cancel_subagent_continue(&session.id);
        state.cancel_background_runs(&session.id);
        // 这些会话派出去的外部任务：已结束的记录随会话一起删（产物文件不动），
        // 还没结束的先取消，让对端迟到的交卷得到「任务已经结束」。
        state.relay.purge_session_finished(&session.id);
        state.relay.cancel_session(&session.id, "所属项目已删除");
    }
    state.with_db(|conn| {
        require_enabled(conn)?;
        project::delete_with_cleanup(conn, &id)
    })
    .map(|cleanup| crate::commands::cleanup_tool_files(state.inner(), cleanup))?;
    if let Some(root) = root {
        let root = std::path::Path::new(&root);
        crate::subagent_reports::remove_project_reports(root);
        // 项目记忆跟项目一起走（内含 `.kivai` 的清理由它自己收尾）。
        crate::project_memory::remove_project_memory(root);
    }
    // 项目没了，绑在它数据边界上的工具窗口也不能继续挂着。
    extension::host::close_all(&app, &state);
    Ok(())
}

/// 在项目下新建会话。归档项目会被 [`project::create_session`] 拒掉。
///
/// `op_id` 的语义和基础那条新建会话一样（见 `ops` 模块）：重投同一个意图返回
/// 同一个会话；用户再点一次是新的意图，会按当前项目重新建一个。`project_id`
/// 进参数指纹——同一个 op id 换了项目就报冲突，不把会话建到别的项目下。
#[tauri::command]
pub async fn create_project_session(
    state: State<'_, AppState>,
    project_id: String,
    op_id: String,
) -> Result<Session> {
    let op_id = crate::ops::require_op_id(&op_id)?;
    let fingerprint = format!("project:{project_id}");
    match state.with_db(|conn| {
        crate::ops::begin(conn, &op_id, "create_project_session", &fingerprint)
    })? {
        crate::ops::Begin::New => {}
        crate::ops::Begin::Done(id) => {
            return match state.with_db(|conn| crate::db::get_session(conn, &id))? {
                Some(s) => Ok(s),
                None => fail("上次新建的会话已经不在了。刷新会话列表，再点一次新建。"),
            };
        }
        crate::ops::Begin::Running => {
            return fail("上一次新建会话还没完成，等它出来再点。");
        }
        crate::ops::Begin::Unknown => {
            return fail("上一次新建会话的结果不确定，先刷新会话列表看看有没有多出会话。");
        }
        crate::ops::Begin::Conflict => {
            return fail("这次请求和之前那次不是同一个操作（操作 id 对不上）。");
        }
    }

    let result = state.with_db(|conn| {
        require_enabled(conn)?;
        project::create_session(conn, &project_id)
    });
    match result {
        Ok(s) => {
            if let Err(e) = state.with_db(|conn| crate::ops::finish_done(conn, &op_id, &s.id)) {
                eprintln!("[幂等] 项目会话已建好但记录没落库：{e}");
            }
            Ok(s)
        }
        Err(e) => {
            let _ = state.with_db(|conn| crate::ops::finish_failed(conn, &op_id));
            Err(e)
        }
    }
}

// ──────────── MCP ────────────
//
// 这里原来有三个命令：列出 / 保存 / 删除 MCP 服务器，配的是库里的 `mcp_servers`
// 表，界面上有对应的设置页。现在服务器写在数据目录下的 `mcp.json` 里，管理界面
// 也**不回到库里**：声明了 `mcp.manage` 能力的工具窗口通过 `deep::mcp::manage`
// 读写的还是这一份文件。命令行没有在这里，因为那组命令要按「调用窗口所属的包
// 有没有这项能力」鉴权。
//
// 另一处写入是「总是允许这个工具」那一栏：`FrontendConfirmer` 把工具名追加到
// 同一个文件的 `permissions.allow` 里（见 `mcp::config::remember_allow`）。

// 这里原来有个 `list_dreams` 命令，就是记忆面板里那块「梦境日志」。
// 2026-10-16 用户要求连它一起删掉：「长期记忆和梦境记忆都是隐藏机制，只给开关，
// 内容不给用户看」——界面上一个字都不提。
//
// **代价是明说过的**：做梦失败从此在界面上完全不可见，`dreams` 表和
// `db::record_dream` 都还在（`deep::dream` 模块头上把它写成「唯一的事后证据」），
// 只是没有界面入口了，要查得查库。用户选了这一档。

// ──────────── 能启动的应用（跑循环之前扫一次）────────────

/// 扫一遍「有哪些应用能启动」。
///
/// **这是唯一一处扫开始菜单的地方。** 2026-10-17 之前它有两个调用点，另一个是给设置
/// 界面那块只读名单用的 `list_launchable_apps`（那个命令连界面一起删了，理由见下面
/// 那段注释）。只剩一个调用点之后，「两处必须扫出同一份名单」这条纪律就不需要了：
/// 名单现在只喂给 `kivai_launch_app`，它拿到的那份就是唯一一份。
///
/// ## 为什么扔进 `spawn_blocking`
///
/// 这一步是同步 IO：读两个环境变量、走两棵目录树、把每个 `.lnk` 的前 64 KB 读出来
/// 搜一遍。`%APPDATA%` 落在漫游盘/网络盘上时能到秒级，放在 tokio 的 worker 上会把
/// 同一个线程上别的任务一起卡住。
///
/// ## 为什么只有 `Ready` 那一档才扫
///
/// 一是「落在工作目录里的一律拒」那条判据得先有工作目录
/// （[`launch::scan_start_menu`] 拿它筛掉工作目录里的快捷方式）；没有目录时
/// 这份名单只能是空。
///
/// 二是别的三档没有原生 `kivai_launch_app`（[`Access::tools_sent`]）。扩展动作
/// 现在没有工作目录也会加载，转发到启动工具时同样会走这里——拿到空名单，
/// 于是什么也启动不了。这是有意的 fail-closed：启动应用要读开始菜单，还要判断
/// 哪些快捷方式落在用户给 AI 的写入范围内；没有数据边界就不放开。
///
/// 扫失败 / 扫不动时拿到的是**空名单**（`unwrap_or_default`，加上 `scan_start_menu`
/// 自己对每个目录的容错）：空名单 = `kivai_launch_app` 什么也启动不了。fail-closed。
pub(crate) async fn scan_apps(access: &Access) -> Vec<launch::App> {
    let Some(ws) = access.workspace() else {
        return Vec::new();
    };
    let ws = ws.clone();
    tokio::task::spawn_blocking(move || launch::scan_start_menu(Some(&ws)))
        .await
        .unwrap_or_default()
}

// 这里原来有个 `list_launchable_apps` 命令和一个 `LaunchableApp` 结构，就是设置面板
// 里那块「能启动的应用」只读名单（`kivai_launch_app` 只认名字，而名字是 Kivai 自己
// 扫出来的，用户看不到就只能靠猜）。
//
// 2026-10-17 用户要求连界面一起删掉，原话：「这个怎么能给用户看呢，不合理，且影响美观」
// ——那份名单是 Kivai 扫出来的内部事实，摆进设置面板既没人要看，又把它撑得又长又杂。
//
// **代价是明说过的**（跟梦境日志那次同一个取向）：用户从此没有「它到底能启动哪些
// 程序」的界面凭据，只能自己说一个名字试试。2026-10-17 起启动成品应用不再弹确认框，
// 所以「操作前看得到要启动哪个程序」也一并没了——这条放行是用户明确要的；
// 能启动什么没有放宽：仍然只认开始菜单的名字，路径和命令宿主照旧拒。
// `scan_apps` 和 `launch::scan_start_menu` 都还在，`kivai_launch_app` 照旧能启动。

// ─────────────────────────── 对话 ───────────────────────────

/// 等用户点确认，最多等多久。
///
/// 五分钟是个上限而不是期望值：它是一个「用户可能离开了一会儿」的量级。等不到**按
/// 拒绝处理**——这一轮会结束，AI 收到的是一句「没等到回应，什么都没做」。
///
/// 为什么必须有这个上限：没有它的话，用户关掉窗口/走开之后，这一轮会**永远挂着**，
/// 界面上的停止按钮转个不停，而它后面那个「正在生成」的锁也一直不放——下一次发送
/// 会排队等着一个已经没人管的确认框。
const CONFIRM_WAIT: Duration = Duration::from_secs(300);

/// 确认框的真身：把 [`Ask`] 推给界面，然后等用户点那一下。
///
/// ## 「本轮」就是这个对象活着的这段时间
///
/// `granted` 记着这一轮里用户说过「这类都允许」的类别。它**不落库、不进 `AppState`**，
/// 就是这一轮的对象里的一个字段——所以「换一轮清零」不是靠某处的代码去清，而是靠
/// 这个对象在下一条消息开始时就不存在了。要让授权跨轮，得先把这个对象活下来，
/// 而那需要一次明确的改动。
///
/// 跨轮的那一档（MCP 的「总是允许这个工具」）走的是**另一个字段** `persistent`：
/// 规则存在 `mcp.json` 的 `permissions.allow` 里，每次开一轮从文件读回来。两种授权
/// 分开装、分开判，因为它们的回收方式完全不同：一个换一句就没了，另一个得去改文件。
///
/// ## 锁纪律
///
/// 和 `AppState` 一样：`granted` / `persistent` 的锁只在同步小函数里进出，
/// **绝不跨 `.await`**。`ask()` 里 await 的时候锁一定是松的——不松的话，另一个工具
/// 的确认会在拿锁那一步卡住，而症状是「界面卡了」。
pub(crate) struct FrontendConfirmer<'a> {
    state: &'a AppState,
    tx: &'a Channel<StreamEvent>,
    /// 这一轮里已经放行过的 key。
    ///
    /// 按 **key** 记（[`GrantKey`]），不按 `AskKind`：跑命令那一档的粒度是**程序名**
    /// （放行 cargo 不等于放行 git），一个 `AskKind` 装不下这件事——按它记的话，
    /// 用户点一下「本轮都允许」就是这一轮**所有**命令都不再问了。
    ///
    /// 写文件那两档仍然是按类别（新建 / 覆盖各一档），不按文件：用户点「本轮都允许
    /// 新建」的意思是「这一轮我不想为每个新文件都点一次」，不是「只允许刚才那一个」。
    granted: Mutex<Vec<GrantKey>>,
    /// 跨轮放行规则（`mcp.json` 的 `permissions.allow`），开一轮时从文件读一次。
    persistent: Mutex<Vec<String>>,
    /// 上面那份规则存在哪个文件里（`AppState::db_path` 旁边的 `mcp.json`）。
    mcp_config: std::path::PathBuf,
    wait: Duration,
    /// 这一轮属于哪条会话。除了写审计，还决定「本轮全部允许」读写哪个旗标——
    /// 并行时那是**按会话**的，不能一条会话点过就把别的会话也放行。
    session: Option<String>,
    /// 这一轮自己的「本轮全部允许」旗标。和 `AppState` 里那条会话的旗标是**同一个
    /// Arc**，所以界面上的「收回」能改到正在跑的这一轮。
    auto_approve: Arc<AtomicBool>,
    /// 这一轮生效的权限档。完全权限下**所有确认都跳过**——包括 MCP 工具和扩展
    /// 动作，也先于用户开的确认策略插件（策略只决定「问不问」，而被跳过的这一轮
    /// 根本不需要它来决定）。
    mode: PermissionMode,
}

impl<'a> FrontendConfirmer<'a> {
    pub(crate) fn new(state: &'a AppState, tx: &'a Channel<StreamEvent>) -> Self {
        Self::with_wait(state, tx, CONFIRM_WAIT)
    }

    /// 等多久可以调——存在的理由是**超时那条路要能测**：不测的话，它就会是那个
    /// 「永远没人知道坏没坏」的分支（`CONFIRM_WAIT` 是五分钟，测试不可能真等）。
    fn with_wait(state: &'a AppState, tx: &'a Channel<StreamEvent>, wait: Duration) -> Self {
        let mcp_config = mcp::config::path(&state.db_path);
        Self {
            state,
            tx,
            granted: Mutex::new(Vec::new()),
            persistent: Mutex::new(mcp::config::load_allow(&mcp_config)),
            mcp_config,
            wait,
            session: None,
            auto_approve: Arc::new(AtomicBool::new(false)),
            mode: PermissionMode::Default,
        }
    }

    /// 带上会话 id。
    ///
    /// 除了审计，还接上这条会话自己的「本轮全部允许」旗标。没带 id 的（测试、
    /// 后台路径）用自己那个独立旗标，不会串到别的会话。
    pub(crate) fn with_session(mut self, session_id: &str) -> Self {
        self.session = Some(session_id.to_string());
        self.auto_approve = self.state.auto_approve_flag(session_id);
        self
    }

    /// 带上这一轮生效的权限档。
    pub(crate) fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self
    }

    /// 这一类（或这个程序 / 这个范围）这一轮已经放行过了吗。
    ///
    /// 收 `Option<&RoundGrant>`：`None` 是**这一档根本没有「本轮都允许」**，
    /// 于是它永远答「没放行过」= 每次都问。答案不来自某处的特判，就是那个字段本身。
    fn is_granted(&self, grant: Option<&RoundGrant>) -> bool {
        let Some(grant) = grant else {
            return false;
        };
        self.granted
            .lock()
            .map(|g| g.contains(&grant.key))
            .unwrap_or(false)
    }

    /// 用户点了「本轮都允许」。
    ///
    /// `None` 那一档**不记**——不是忘了，是这一档不给这个按钮（见 [`RoundGrant`]）。
    /// 判据是那个字段本身，界面那头看的是同一个字段。不要按 `kind` 加特判——
    /// 那等于后端自己记着一份例外，两份判据迟早会分家。
    fn grant(&self, grant: Option<&RoundGrant>) {
        let Some(grant) = grant else {
            return;
        };
        if let Ok(mut g) = self.granted.lock()
            && !g.contains(&grant.key)
        {
            g.push(grant.key.clone());
        }
    }

    /// 这条规则是不是已经**跨轮**放行过了。
    ///
    /// 同样收 `Option`：`None`（本地的写文件/跑命令）永远答「没有」，于是每次都问。
    /// 判据是 `Ask::persist` 那个字段本身，不按 `kind` 特判。
    fn is_persistently_allowed(&self, rule: Option<&str>) -> bool {
        let Some(rule) = rule else {
            return false;
        };
        self.persistent
            .lock()
            .map(|rules| mcp::config::is_allowed(&rules, rule))
            .unwrap_or(false)
    }

    /// 把一条「总是允许」写进 `mcp.json`，并记到这一轮的内存里。
    ///
    /// **先落盘、再放行**：写失败时这一次也不执行（调用方会把它转成拒绝）。反过来
    /// 的话，用户以为自己按的是「以后都不问了」，实际上只放行了这一次，下次照问，
    /// 而界面上什么都没说。
    fn remember(&self, rule: &str) -> std::result::Result<(), String> {
        mcp::config::remember_allow(&self.mcp_config, rule).map_err(|e| e.to_string())?;
        if let Ok(mut rules) = self.persistent.lock()
            && !rules.iter().any(|r| r == rule)
        {
            rules.push(rule.to_string());
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Confirmer for FrontendConfirmer<'_> {
    async fn ask(
        &self,
        tool: &str,
        brief: &Ask,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, super::policy::ToolFailure> {
        use super::policy::ToolFailure;

        // 完全权限：这一档的全部含义就是「不再问」。放在最前面，因为它比下面
        // 每一条都宽——MCP 工具、扩展动作、确认策略插件一概跳过。图像/视频生成
        // 也在这条捷径里：用户 2026-10-31 把它改回和别的工具同一套放行规则。
        //
        // 注意这里跳过的只是「确认」这一层。能力边界、程序白名单/黑名单、
        // `requires_window`、扩展能力声明、路径规范化都在更早的工具层判过，
        // 它们**不因这一档而消失**；真被拒了，工具自己会回一条失败结果。
        if self.mode == PermissionMode::Full {
            return Ok(true);
        }

        // 用户在本轮点了「本轮全部允许」→ 剩下的调用**连事件都不发**。
        // 放在最前面，因为它比下面两种放行都宽：它不挑工具、不挑范围。
        if self.auto_approve.load(Ordering::SeqCst) {
            return Ok(true);
        }

        // 用户给某个「确认策略」插件授权过这一档 → 记一条审计，直接过，**连事件都不发**。
        //
        // 放在「本轮全部允许」之后、本轮/跨轮放行之前：策略是用户自己开的长期规则，
        // 先判它，审计里才不会漏掉那些「本来就已经免问」的调用。它只决定问不问——
        // 路径、程序黑名单、能力、窗口这些判断全在更早的地方做完了。
        //
        // 审计写失败**不影响执行**：用户已经授权过，这里只是一份记录。
        if let Some(scope) = brief.scope
            && let Some(plugin) = self.state.extension_policy.is_active(scope)
        {
            let _ = self.state.with_db(|conn| {
                crate::deep::extension::policy::log(
                    conn,
                    &plugin,
                    scope,
                    tool,
                    &brief.summary,
                    self.session.as_deref(),
                )
            });
            return Ok(true);
        }

        // 这一轮已经放行过这一类（或者这个程序 / 这个范围）→ 直接过，**连事件都不发**。
        //
        // 发了一起的话界面上会再弹一次框，而用户上一句刚说过「这类别问了」；
        // 更糟的是他会学到「这个框可以无脑点允许」——那道闸门失效就是从这一步开始的。
        // 跨轮放行同理：用户上次点过「总是允许这个工具」，这一次**连事件都不发**。
        if self.is_granted(brief.grant.as_ref())
            || self.is_persistently_allowed(brief.persist.as_deref())
        {
            return Ok(true);
        }

        let (id, rx) = self.state.open_confirm();
        if self
            .tx
            .send(StreamEvent::ToolConfirm {
                id: id.clone(),
                name: tool.to_string(),
                summary: brief.summary.clone(),
                preview: brief.preview.clone(),
                // 覆盖的时候是那个文件现在的内容（`Ask` 里已经在手上，这儿只是搬过去）
                existing: brief.existing.clone(),
                // 哪一档动作。**判据只有这一个**（界面照它决定标题、摆哪几块内容），
                // 所以拼写由 `AskKind::wire` 一处说了算。
                kind: brief.kind.wire().to_string(),
                // 「本轮都允许」那个按钮画不画。**界面照它画，不由 `kind` 自己推**：
                // 推的话就有「按钮在这儿、点了没用」的一天，而那正是这个框最怕的
                // 那种分歧（用户上一句刚说过「这类别问了」，他学到的却是这个框可以
                // 无脑点允许）。能不能放行由 `Ask::grant` 一处说了算。
                can_grant: brief.grant.is_some(),
                // 那个按钮写什么。和 key 一起从 `RoundGrant` 来——界面不按 `kind`
                // 猜文案，否则「放行的是终端、按钮写着文件」这种分歧只会在用户
                // 点下去以后才暴露。
                grant_label: brief.grant.as_ref().map(|g| g.label.to_string()),
                // 「总是允许这个工具」画不画。判据是 `Ask::persist` 有没有值，
                // 和后端记不记账是同一个字段（本版只有 MCP 工具为 true）。
                can_remember: brief.persist.is_some(),
            })
            .is_err()
        {
            // 事件都发不出去（界面已经不在了）→ 没有可等的对象，立刻收工。
            // **不能等**：等下去只会等到超时。
            self.state.close_confirm(&id);
            return Err(ToolFailure::denied(format!(
                "界面那边收不到确认框了，所以「{tool}」没有执行——什么东西都没动。"
            )));
        }

        // 三条路同时等：用户点了 / 这一轮被取消（Esc、新一轮）/ 等太久。
        //
        // 后两条都必须先 `close_confirm`（下面那行），否则槽里会留着一个没人认领的
        // 框——它的 id 还在，用户后来点下去的话 `resolve_confirm` 会把它收下，
        // 而那时候已经没有任何人在等了（`send` 到一条死管道里，谁都不知道）。
        let verdict = tokio::select! {
            got = rx => got.ok(),
            _ = cancel.cancelled() => None,
            _ = tokio::time::sleep(self.wait) => None,
        };
        self.state.close_confirm(&id);

        match verdict {
            Some(Verdict::Allow) => Ok(true),
            Some(Verdict::AllowRound) => {
                self.grant(brief.grant.as_ref());
                Ok(true)
            }
            // 「本轮全部允许」：不动 `granted` 表，直接置上**这条会话**的旗标。
            // 后续的 `ask()` 第一行就会短路——连 `Ask` 都不再摆给用户看。
            Some(Verdict::AllowAllRound) => {
                self.auto_approve.store(true, Ordering::SeqCst);
                Ok(true)
            }
            // 「总是允许这个工具」——写进配置文件，跨轮生效。
            Some(Verdict::AllowAlways) => {
                let Some(rule) = brief.persist.as_deref() else {
                    // 前端不画这个按钮（`can_remember` 为 false）。真收到就按
                    // 「允许这一次」处理，绝不偷偷把它记成一条持久规则。
                    return Ok(true);
                };
                if let Err(e) = self.remember(rule) {
                    return Err(ToolFailure::denied(format!(
                        "你点了「总是允许」，但这条规则没能存下来：{e}\
                         所以「{tool}」没有执行——什么东西都没动。下次还会问你。"
                    )));
                }
                Ok(true)
            }
            // 用户明确拒绝：由 `policy::confirm` 去写那句「不要重试」——
            // 那里同时管着别的拒绝来源，措辞只有一份。
            Some(Verdict::Deny) => Ok(false),
            // 取消和超时**都不是允许**。这两句要说清「没等到」，因为用户听到的
            // 「你没允许」在他是按了 Esc 的情况下是不对的——他没拒绝，他只是走了。
            None if cancel.is_cancelled() => Err(ToolFailure::denied(format!(
                "用户中断了这一轮，所以「{tool}」没有执行——什么东西都没动。"
            ))),
            None => Err(ToolFailure::denied(format!(
                "等了 {} 分钟没等到你的回应，所以「{tool}」没有执行——什么东西都没动。\
                 要让它接着做的话，再发一次消息，然后留意那个确认框。",
                self.wait.as_secs() / 60
            ))),
        }
    }
}

/// 用户在确认框上点了。
///
/// ## id 对不上就是 no-op
///
/// 界面重复发同一个 id（双击）、旧的一轮迟到的回应、或者两个框前后脚换了位置——
/// 这些都会走到「对不上」这条路上。**不许 panic、不许落到下一个框上**：认错的话，
/// 用户在 A 上点的「允许」会兑现 B 的写入，而两件事在他眼里毫无关系。
///
/// 返回 `Ok(())` 而不是报错：对前端来说「这条命令没生效」和「这条命令失败了」不需要
/// 区分——两种情况它都不做任何补救（框该关还是关，界面状态由事件那边决定）。
#[tauri::command]
pub async fn confirm_tool(
    state: State<'_, AppState>,
    id: String,
    verdict: Verdict,
) -> Result<()> {
    state.resolve_confirm(&id, verdict);
    Ok(())
}

/// 用户在本轮中途收回「全部允许」。
///
/// 只影响**还没发生**的调用：已经跑完的那些收不回来。收回之后，下一次工具调用
/// 重新弹确认框。它不发事件——界面自己知道点了什么，状态栏徽标也跟着本地状态收掉。
#[tauri::command]
pub async fn revoke_auto_approve(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<()> {
    state.set_auto_approve(&session_id, false);
    Ok(())
}

/// 这一轮该在**回复末尾**告诉用户的话（没有就是 `None`）。
///
/// 落点只有一个（用户 2026-10-16 定的：这类话要添在回复里，不挂在底部横幅上——
/// 横幅活不过一次重开，而这几句恰恰都是要照着做的），但**说什么是分两组的**，
/// 分岔就是 [`Access::tools_sent`]——也就是「这一轮到底有没有带工具出去」：
///
/// ## 有工具那一档（`Ready`）：三种「工具在，但这一轮没走通」
///
/// 1. 服务商回了 400，说这个模型不支持工具调用（`unsupported_tools`）→ 换模型。
///    识别在 `provider::tools_unsupported`，那句话在 `TOOLS_UNSUPPORTED_HINT`。
/// 2. 模型把工具调用**写成了正文**（这一轮没调成）→ 换模型 + 已经记进名单了。
/// 3. 模型把工具**结果**写成了正文（这一轮压根没调）→ 别信那段。
///
/// 三个不会同时有值：后两个只在「没有工具调用 = 这一轮结束」那条路上记下来
/// （而且它们互斥——同一个分支里的 if/else），第 1 个是 `Err` 那条路。
///
/// ## 没有工具的那两档（`NoWorkspace` / `Broken`）：说的是**状态**，不是模型
///
/// 这一轮一个工具都没发出去（`tools_sent` 为假：没有本地工具，也没有连上的 MCP），
/// 所以那两种情形的结论整个反过来了：
///
/// - 正文里那段工具痕迹**是编的**——它想调也没得调，是照着自己想调的样子写出来的。
/// - **绝不能**说「这个模型不支持工具调用」：它连工具声明都没收到，从「没调成」
///   推不出「不会调」。实测里 7B 模型在这一档恰恰就是照旧写出了工具调用——
///   冤枉它的话，它会进那份「用不上工具调用的模型」名单，而用户界面上删不掉。
/// - 该说的是「这一轮为什么没有工具」＋「去哪儿解决」，那句话在 [`Access::notice`]。
///
/// 那两档里**要不要添**这句话，看两个信号，都没有就不添（「今天天气怎么样」不该被
/// 塞一句工作目录的事）：模型自己写出了工具痕迹（它显然想调工具），或者**用户这一句
/// 像是在要求动他的电脑**（`needs_computer`，前端判的，和基础那条路同一份判据）。
///
/// 说明用的是 [`provider::as_reply_note`]：前面那条分隔线是「这句不是模型说的」
/// 的唯一判据，和关着深度AI 时那句指路（`deep::off_reply`）用的是同一个。
/// ## 和 [`Access`] 的关系
///
/// `tools_sent` 不能从 [`Access`] 推：MCP 工具与工作目录并列，
/// 没有工作目录时本地工具一个都没有、它们却可能已经发出去了。拿
/// `access.tools_sent()` 判，会把这一轮错归到「没有工具」那一档，然后对着一段
/// **其实能用工具**的回答说「这段是编的」。所以调用方把**真正**发出去的结论传进来。
///
/// 两个「没加载成」的附注（MCP 服务器没连上、扩展包没加载成）和工具
/// 有没有发出去无关：它们是**这一轮有东西没生效**，得告诉用户，否则他会以为
/// 自己写的那条配置被忽略了，而实际上它可能一行都没被读到。
fn reply_note_with_tools(
    outcome: &agent::AgentOutcome,
    unsupported_tools: bool,
    access: &Access,
    needs_computer: bool,
    tools_sent: bool,
    mcp: &McpReport,
    extension_errors: &[String],
    skill_docs_hint: Option<String>,
    mcp_tools: usize,
    web_tools: usize,
) -> Option<String> {
    let errors = join_notes_opt(
        join_notes_opt(
            mcp_errors_note(mcp),
            extension_errors_note(extension_errors),
        ),
        skill_docs_hint,
    );

    // ── 没有工具的那一档 ──
    if !tools_sent {
        let faked = outcome
            .text_tool_call
            .as_ref()
            .map(|t| t.tool.as_str())
            .or_else(|| outcome.text_tool_result.as_ref().map(|t| t.tool.as_str()));
        if faked.is_none() && !needs_computer {
            // 没有工具也没有编造，但服务器/扩展包没加载成这件事仍然要说——用户刚配了
            // 一台服务器或者刚加了一个扩展，他得知道这一轮为什么没生效。
            return errors.map(|e| provider::as_reply_note(&e));
        }
        let notice = access.notice_with_tools(mcp_tools, web_tools)?;
        let hint = match faked {
            Some(tool) => format!(
                "⚠️ 上面那段**是编的**：这一轮它一个工具都没调成——它想调「{tool}」，\
                 而这一轮我手里根本没有工具。那段里的文件名、路径一个字都别信。\n{notice}"
            ),
            None => notice,
        };
        let hint = join_notes(hint, errors);
        return Some(provider::as_reply_note(&hint));
    }

    // ── 有工具的那一档 ──
    let hint = outcome
        .text_tool_call
        .as_ref()
        .map(|t| provider::text_tools_unsupported_hint(&t.tool, &t.excerpt))
        .or_else(|| {
            outcome
                .text_tool_result
                .as_ref()
                .map(|t| provider::text_tool_result_hint(&t.tool, &t.excerpt))
        })
        .or_else(|| unsupported_tools.then(|| provider::TOOLS_UNSUPPORTED_HINT.to_string()));

    let hint = join_notes_opt(hint, errors)?;
    Some(provider::as_reply_note(&hint))
}

/// 前端要的一行产出：记录本身 + 会话名 + 两个**现在**才算得出来的状态。
///
/// `missing` 和 `message_exists` 都不落库：前者是磁盘现状（记录活着、文件可能已经被
/// 用户挪走），后者要看消息表（会话删了、`/clear` 了，记录仍然留着）。存下来就会
/// 变成一份迟早过期的副本。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputView {
    pub id: String,
    pub session_id: String,
    pub session_title: Option<String>,
    pub message_id: Option<String>,
    pub message_exists: bool,
    pub kind: crate::domain::OutputKind,
    pub title: String,
    pub summary: Option<String>,
    pub path: String,
    pub created_at: i64,
    pub missing: bool,
}

/// 全部会话共用的那一张产出列表，新的在前。
#[tauri::command]
pub async fn list_outputs(state: State<'_, AppState>) -> Result<Vec<OutputView>> {
    let rows = state.with_db(db::list_outputs)?;
    Ok(rows
        .into_iter()
        .map(|r| OutputView {
            // **每次读的时候现看**，不落库：用户挪走一个文件，列表下一条消息就该
            // 显示「不在了」，而不是永远停在登记那天的样子。
            missing: !std::path::Path::new(&r.output.path).exists(),
            id: r.output.id,
            session_id: r.output.session_id,
            session_title: r.session_title,
            message_id: r.output.message_id,
            message_exists: r.message_exists,
            kind: r.output.kind,
            title: r.output.title,
            summary: r.output.summary,
            path: r.output.path,
            created_at: r.output.created_at,
        })
        .collect())
}

/// 点一下产出：用系统默认程序打开。记录说的是文件夹就打开文件夹——
/// `ShellExecuteW` 对目录的默认动作就是打开它，和 `kivai_open` 走同一处。
#[tauri::command]
pub async fn open_output(state: State<'_, AppState>, id: String) -> Result<()> {
    let out = state
        .with_db(|conn| db::get_output(conn, &id))?
        .ok_or_else(|| crate::error::KivaiError::Msg("这条产出记录已经不在了。".into()))?;
    let path = std::path::PathBuf::from(&out.path);
    if !path.exists() {
        return fail(format!(
            "「{}」已经不在了，可能被移动或删除了。可以点「在资源管理器里显示」看看它原来在哪。",
            out.path
        ));
    }
    // 登记时挡过一次，这里再挡一次：记录可能是老版本写进来的，而且这条命令
    // 是前端直接调的，不该假设任何前置检查发生过。
    if let Some(ext) = super::tools::opener::blocked_ext(&path) {
        return fail(format!(
            "「{}」是 .{ext} 文件，打开它等于运行它，这里不打开。",
            out.path
        ));
    }
    tokio::task::spawn_blocking(move || super::tools::opener::shell_open(&path))
        .await
        .map_err(|e| crate::error::KivaiError::Msg(format!("打开时出错：{e}")))?
        .map_err(crate::error::KivaiError::Msg)
}

/// 在资源管理器里标出这个文件（或者打开它所在的文件夹）。
///
/// 用 `explorer /select,` 而不是 `ShellExecuteW`：后者对文件是「打开」，而这一路
/// 要的是**看见它在哪儿**。参数走 `Command` 的 argv，不经过 shell 字符串拼接，
/// 路径里的空格、逗号、`&` 都不用自己转义。
#[tauri::command]
pub async fn reveal_output(state: State<'_, AppState>, id: String) -> Result<()> {
    let out = state
        .with_db(|conn| db::get_output(conn, &id))?
        .ok_or_else(|| crate::error::KivaiError::Msg("这条产出记录已经不在了。".into()))?;
    let path = std::path::PathBuf::from(&out.path);
    tokio::task::spawn_blocking(move || reveal(&path))
        .await
        .map_err(|e| crate::error::KivaiError::Msg(format!("打开时出错：{e}")))?
}

#[cfg(windows)]
pub(crate) fn reveal(path: &std::path::Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    /// 不弹控制台窗口。explorer 是 GUI 程序，平时不会弹，但 `Command` 起它时
    /// 带上这个标志更稳（和别的后台进程一致）。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let target = if path.exists() {
        super::paths::display(path)
    } else {
        // 文件没了就去它**原来所在的目录**：那正是用户要找的东西。
        super::paths::display(path.parent().unwrap_or(path))
    };
    std::process::Command::new("explorer")
        .arg(format!("/select,{target}"))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| crate::error::KivaiError::Msg(format!("没能在资源管理器里显示它：{e}")))
}

#[cfg(not(windows))]
pub(crate) fn reveal(path: &std::path::Path) -> Result<()> {
    let dir = path.parent().unwrap_or(path);
    super::tools::opener::shell_open(dir).map_err(crate::error::KivaiError::Msg)
}

/// 只移除列表里那一行记录，**文件一个字节都不动**。
///
/// 删除文件是另一档事（`kivai_shell`），而且要用户确认；这个按钮的字面意思是
/// 「我不想在这个列表里看到它了」，把它做成删文件是在赌用户没看清。
#[tauri::command]
pub async fn remove_output(state: State<'_, AppState>, id: String) -> Result<()> {
    state.with_db(|conn| db::delete_output(conn, &id))
}

/// 批量版：一次清掉面板里选中的多条记录，语义和 [`remove_output`] 一样，
/// **仍然不删磁盘文件**。返回实际删掉的条数。
#[tauri::command]
pub async fn remove_outputs(state: State<'_, AppState>, ids: Vec<String>) -> Result<usize> {
    state.with_db(|conn| db::delete_outputs(conn, &ids))
}

/// 测试用的简版：没有 MCP，`tools_sent` 从 [`Access`] 推。
///
/// 生产路径上永远走 [`reply_note_with_tools`]——那里的 `tools_sent` 是**真正**
/// 发出去的那一份（含扩展和 MCP）。这个包装只让那些「本地工具」的测试少写参数。
#[cfg(test)]
fn reply_note(
    outcome: &agent::AgentOutcome,
    unsupported_tools: bool,
    access: &Access,
    needs_computer: bool,
) -> Option<String> {
    reply_note_with_tools(
        outcome,
        unsupported_tools,
        access,
        needs_computer,
        access.tools_sent(),
        &McpReport::default(),
        &[],
        None,
        0,
        0,
    )
}

/// 这一轮里有没有「按名字读技能、但技能库里没有这个名字」的调用。
///
/// 返回模型想找的那个名字（参数里能读出来时），空串表示读不出来。只看
/// `kivai_skill` 的 `read`：`NotFound` 是 [`skills::resolve_in`] 唯一的输出，
/// 错误摘要以 [`skills::NOT_FOUND_PREFIX`] 开头；其它读失败（同名冲突、文件
/// 不在）不算——项目文档可能只是没写全，不该把用户叫起来。
fn missing_skill_from_docs(outcome: &agent::AgentOutcome) -> Option<String> {
    let trace = outcome.traces.iter().rev().find(|trace| {
        trace.name == "kivai_skill"
            && trace.outcome == crate::domain::ToolOutcome::Failed
            && trace
                .summary
                .starts_with(crate::deep::skills::NOT_FOUND_PREFIX)
    })?;
    Some(
        serde_json::from_str::<serde_json::Value>(&trace.arguments)
            .ok()
            .and_then(|args| {
                args.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default(),
    )
}

/// MCP 服务器连不上时那一小段。**一台失败不连累别的**——所以它是附注，不是错误。
fn mcp_errors_note(mcp: &McpReport) -> Option<String> {
    if mcp.errors.is_empty() {
        return None;
    }
    let mut s = String::from("⚠️ 这一轮有 MCP 服务器没连上：\n");
    for e in &mcp.errors {
        s.push_str(&format!("- {}\n", flatten(e)));
    }
    s.push_str(
        "其余工具照常用。要改配置的话，打开「扩展 → 工具 → 开元工具 → MCP → MCP 服务器」\
         （开元插件开着时才有这一轮连接）；也可以直接编辑 `mcp.json`，路径见「设置 → 深度设置」。",
    );
    Some(s)
}

/// 扩展包没加载成时那一小段。
///
/// 和 MCP 同一条纪律：一个包坏了不连累别的，但**必须说**——用户刚把
/// 一个 `extension.json` 放进工作目录，下一轮发现模型完全不知道它，唯一的解释
/// 入口就是这段话。指向扩展管理器，而不是让用户去猜三个目录里哪个写错了。
fn extension_errors_note(errors: &[String]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    let mut s = String::from("⚠️ 扩展有几项这一轮没加载：\n");
    for e in errors {
        s.push_str(&format!("- {}\n", flatten(e)));
    }
    s.push_str(
        "其余扩展照常用。去扩展管理器看标红的那一条，按错误码改 `extension.json`，\
         下一轮会重新扫描。",
    );
    Some(s)
}

/// 一条错误压成一行、掐到 400 字符：错误本身已经是人话，但长度没有上限，
/// 一条挂在回复末尾的说明不该被一段堆栈撑爆。
fn flatten(e: &str) -> String {
    e.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(400)
        .collect()
}

/// 两段说明拼在一起，空的那段不占位置。
fn join_notes(a: String, b: Option<String>) -> String {
    match b {
        Some(b) => format!("{a}\n\n{b}"),
        None => a,
    }
}

fn join_notes_opt(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 一轮深度对话的来源。
///
/// `User` 是用户真发了一条消息；`Resume` 是后台子 Agent 交回结果之后，替主对话
/// 接着跑一轮（见 [`super::supervisor::background`]）。两者后面的门禁、工具表、
/// 落库路径**完全是同一套**，只有「这一轮的消息从哪来」不同——所以是同一个函数
/// 里的一个分支，而不是两条各写一遍的实现。
enum DeepTurn {
    User {
        session_id: String,
        endpoint_id: String,
        model: String,
        content: String,
        needs_computer: bool,
        web_enabled: Option<bool>,
        attachments: Option<Vec<crate::attachment::AttachmentArg>>,
    },
    Resume {
        session_id: String,
        /// 联网开不开。后台续聊沿用派活那一轮的结论。
        web_enabled: bool,
        /// 后台续聊自己的取消令牌（不是 `begin_generation` 那个槽位）。
        ///
        /// 续聊不能占用户那一轮的槽位：占上之后用户就没法在同一条会话里开口。
        /// 用户一发消息就取消它（见 `AppState::cancel_subagent_continue`）。
        cancel: CancellationToken,
    },
    /// 用户在计划卡片上点了某个选项。没有新的用户消息，选择已经由
    /// [`answer_plan_choice`] 写进计划；`note` 只活这一轮请求，告诉模型
    /// 用户选了什么、接下来直接做。
    PlanChoice {
        session_id: String,
        /// 给模型的说明（不落库）。计划里的 `decisions` 才是长期记录。
        note: String,
        /// 联网沿用用户当前这一档开关。
        web_enabled: Option<bool>,
    },
}

/// 发一条消息，走深度AI 的 agent 循环（可能会调几轮工具）。
///
/// 和 `commands::send_message` 的关系、以及为什么是平行的一条而不是包装，
/// 见本文件顶部的说明。参数形状刻意保持一致（加上 `tools` 相关的事件差异），
/// 前端两条路可以共用同一份调用代码。
#[tauri::command]
pub async fn send_message_deep(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    session_id: String,
    endpoint_id: String,
    model: String,
    content: String,
    // `needs_computer`：这一句像是在要求动用户电脑上的东西吗。**和基础那条路同一份
    // 判据**（前端 `src/lib/needsComputer.ts` 算的），两条路共用，不各写一份。
    // 深度这条路只在「工作目录没设/打不开」时用它——那时候手里没有工具，用户问文件
    // 的事得有人告诉他为什么（见 `reply_note`）。函数参数上不能挂文档，所以写在这儿。
    needs_computer: bool,
    // 联网开不开。`Some(false)` 才关；缺省按开（老前端不发这个字段）——
    // 默认值和基础那条路必须是同一个，两条路各说各的话会变成「深度AI 开着
    // 联网偷偷关了」。
    web_enabled: Option<bool>,
    // 用户随这条消息加的附件。和基础那条路**同一份校验**（`attachment::prepare`）。
    attachments: Option<Vec<crate::attachment::AttachmentArg>>,
    on_event: Channel<StreamEvent>,
) -> Result<()> {
    // 用户开口了：这个会话里还在跑的自动续聊立刻收手。续聊用的是自己的令牌，
    // 不会碰到这一轮；这里只取消它，不让两条流往同一个会话里交错写消息。
    state.cancel_subagent_continue(&session_id);
    send_deep(
        &state,
        &app,
        DeepTurn::User {
            session_id,
            endpoint_id,
            model,
            content,
            needs_computer,
            web_enabled,
            attachments,
        },
        on_event,
    )
    .await
}

/// 用户在计划卡片上点了某个选项。
///
/// 和 `send_message_deep` 的区别只有一条：**不落用户消息**。选择直接写进计划的
/// `decisions`（长期记录），这一轮再从请求尾部告诉模型选了什么。界面上不会多出
/// 一条用户消息，模型也不会把同一个问题再问一遍。
#[tauri::command]
pub async fn answer_plan_choice(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    session_id: String,
    step_id: String,
    option_index: usize,
    web_enabled: Option<bool>,
    on_event: Channel<StreamEvent>,
) -> Result<()> {
    // 用户开口了：这条会话里还在跑的后台续聊立刻收手。
    state.cancel_subagent_continue(&session_id);
    let (saved, option) = state.with_db(|conn| {
        crate::plan::answer_blocked(conn, &session_id, &step_id, option_index)
    })?;
    // 先让界面把卡片收起来，再开始跑这一轮。计划已经落库，事件发不出去也不影响。
    let _ = app.emit("plan-changed", crate::plan::PlanSummary::of(&saved));

    let note = format!(
        "## 用户从选项里选了一项\n\n\
         用户刚刚选的是第 {} 项：「{}」。\n\
         计划里那一步已经解除 blocked、改回进行中，选择已经写进 `decisions`——\
         不用再写一遍。直接按这个选择继续做，不要把同一个问题再问一遍。\n\
         选项里的「我」指助手本人，「你」指用户；按这个关系判断动作由谁做。\n\
         只有确实还缺必要信息时才可以重新 blocked。那时候不要沿用这次选择，\
         并在 `checked` 里写清已经做完、改动过什么。",
        option_index + 1,
        option
    );
    send_deep(
        &state,
        &app,
        DeepTurn::PlanChoice {
            session_id,
            note,
            web_enabled,
        },
        on_event,
    )
    .await
}

/// 后台子 Agent 完成后替主对话接着跑一轮。不落用户消息，见 [`turn::resume_with_sections`]。
///
/// 事件走调用方给的信道：后台这条路前端没有挂着的流，所以传一个丢弃式的
/// `Channel`；用户在看这一条会话时，界面靠 `subagent-continued` 事件重新读库。
pub(crate) async fn continue_deep(
    app: &tauri::AppHandle,
    session_id: &str,
    web_enabled: bool,
    cancel: CancellationToken,
    on_event: Channel<StreamEvent>,
) -> Result<()> {
    let state = app.state::<AppState>();
    send_deep(
        state.inner(),
        app,
        DeepTurn::Resume {
            session_id: session_id.to_string(),
            web_enabled,
            cancel,
        },
        on_event,
    )
    .await
}

/// 两种入口共用的主体。`state` 是 `&AppState`（后台任务从 `AppHandle` 拿），
/// 命令层传进来时自动解掉 `State` 那一层。
async fn send_deep(
    state: &AppState,
    app: &tauri::AppHandle,
    turn_req: DeepTurn,
    on_event: Channel<StreamEvent>,
) -> Result<()> {
    // 这一轮的总耗时，过程头部「已完成，用时…」用它，不是工具耗时之和。
    let turn_started = std::time::Instant::now();
    let background_resume = matches!(turn_req, DeepTurn::Resume { .. });
    let plan_choice_turn = matches!(turn_req, DeepTurn::PlanChoice { .. });
    // 这两种入口都没有「这一轮新写的用户消息」。区别在权限和记忆：后台续聊没人
    // 在屏幕前，用后台确认器、不挂记忆工具；卡片选择是用户在屏幕前做的决定，
    // 走正常权限和记忆，只是不落一条用户消息。
    let no_user_message = background_resume || plan_choice_turn;
    let (session_id, endpoint_id, model, content, attachments, needs_computer, web_enabled, resume_cancel, plan_choice_note) =
        match turn_req {
            DeepTurn::User {
                session_id,
                endpoint_id,
                model,
                content,
                needs_computer,
                web_enabled,
                attachments,
            } => {
                let content = content.trim().to_string();
                // 只有附件、没有文字也是合法的一条消息（拖进来一张图直接问是常态）。
                let audio_dir = crate::attachment::audio_store_dir(&state.data_dir());
                let attachments =
                    crate::attachment::prepare(attachments.unwrap_or_default(), &audio_dir)
                        .map_err(|e| crate::error::KivaiError::Msg(e.message().to_string()))?;
                if content.is_empty() && attachments.is_empty() {
                    return fail("消息是空的。");
                }
                if model.trim().is_empty() {
                    return fail("还没选模型。去「设置 → AI模型」里选一个。");
                }
                // 会话自己的模型是唯一事实来源：另一个窗口（小对话浮窗等）
                // 拿着旧副本发来的消息，也不能用旧模型跑这一轮。会话还没记过
                // 模型（新会话）才用前端传来的这一份，首轮由 `turn::prepare` 补记。
                let (endpoint_id, model) = state.with_db(|conn| {
                    let Some(s) = db::get_session(conn, &session_id)? else {
                        return fail("这个会话不见了。");
                    };
                    Ok(match (s.endpoint_id, s.model) {
                        (Some(ep), Some(m)) if !ep.is_empty() && !m.is_empty() => (ep, m),
                        _ => (endpoint_id, model),
                    })
                })?;
                (
                    session_id,
                    endpoint_id,
                    model,
                    content,
                    attachments,
                    needs_computer,
                    web_enabled,
                    None,
                    None,
                )
            }
            // 续聊用的是会话上次的接入点和模型；读不到就明确报错，不猜一个。
            DeepTurn::Resume {
                session_id,
                web_enabled,
                cancel,
            } => {
                let (endpoint_id, model) = state.with_db(|conn| {
                    let Some(s) = db::get_session(conn, &session_id)? else {
                        return fail("这个会话不见了。");
                    };
                    let Some(endpoint_id) = s.endpoint_id else {
                        return fail("这个会话没有接入点，没法接着跑。");
                    };
                    let Some(model) = s.model else {
                        return fail("这个会话没有模型记录，没法接着跑。");
                    };
                    Ok((endpoint_id, model))
                })?;
                (
                    session_id,
                    endpoint_id,
                    model,
                    String::new(),
                    crate::attachment::PreparedAttachments::default(),
                    false,
                    Some(web_enabled),
                    Some(cancel),
                    None,
                )
            }
            // 卡片选择：同样用会话上次的接入点和模型。
            DeepTurn::PlanChoice {
                session_id,
                note,
                web_enabled,
            } => {
                let (endpoint_id, model) = state.with_db(|conn| {
                    let Some(s) = db::get_session(conn, &session_id)? else {
                        return fail("这个会话不见了。");
                    };
                    let Some(endpoint_id) = s.endpoint_id else {
                        return fail("这个会话没有接入点，没法接着跑。");
                    };
                    let Some(model) = s.model else {
                        return fail("这个会话没有模型记录，没法接着跑。");
                    };
                    Ok((endpoint_id, model))
                })?;
                (
                    session_id,
                    endpoint_id,
                    model,
                    String::new(),
                    crate::attachment::PreparedAttachments::default(),
                    false,
                    web_enabled,
                    None,
                    Some(note),
                )
            }
        };

    // 这一轮到底能不能动他的电脑——**一次问清，顺序在 `gate` 里**。2026-10-28 之后
    // 本机工具只跟工作目录走（基础功能），只有**项目会话**还会因为深度AI 关着被拒。
    // 后面所有分支读的都是这一个值：带不带工具、提示词里说「你能做什么」、回复末尾
    // 要不要交代哪一句。
    //
    // 走到 `Off` 说明前端状态过期了（或者是代码 bug）：未分组会话只要工作目录能用就
    // 该走这条命令。这里**不**默默按基础对话跑完——那样用户会得到一个看起来正常、
    // 实际上少了一整层能力的回答，而这正是最难发现的一类错。
    let access = state.with_db(|conn| gate::check(conn, Some(&session_id)))?;
    if matches!(access, gate::Access::Off) {
        return fail(
            "这个会话挂在项目下，项目仍属于深度AI。先去「设置 → 深度设置」打开深度AI，再发一次。",
        );
    }

    // 深度AI 总开关：项目、深度记忆、做梦、扩展（含 MCP）仍归它管。本机文件工具
    // 不看了——但下面这两块要看。
    //
    // 权限档和开关一起读：整轮只用这一次的结果，中途用户改开关/权限也不会让
    // 这一轮变成「一半按旧档、一半按新档」。生效值由 `effective` 给出——深度AI
    // 关着时完全权限自动落回默认权限（和 `snapshot` 报给界面的是同一条规则）。
    let (deep_on, mode) = state.with_db(|conn| {
        let on = super::enabled(conn);
        Ok((on, crate::permission::load(conn).effective(on)))
    })?;

    // 记忆工具和事实层常驻是**同一件事的两半**，用一个布尔值贯穿：
    // 挂在工具表上、决定 `turn::prepare` 用哪种召回、决定要不要跳过这一轮的
    // 固定 `query_vector`。工具是只读且不依赖工作目录的，权限档/工作目录/
    // 按需加载都不会把它过滤掉，所以「工具在」和「这个布尔值为真」等价
    // （下面有一条 `debug_assert` 钉住）。
    //
    // 续聊（后台子 Agent 完成后自动接话）不是用户的新问题：不做深度召回，
    // 也不挂工具，和改前一样。
    let memory_tool_on = !background_resume && deep_on;
    let deep_recall = if memory_tool_on {
        turn::DeepRecall::FactsOnly
    } else {
        turn::DeepRecall::Full
    };

    // `/et` / `/ep` 是**扩展创作**，属于深度AI。前端也按同一个开关隐藏这两条命令，
    // 但前端状态可能是过期的，所以在这里再判一次。放在 `turn::prepare` **之前**：
    // 否则用户消息已经落库、助手那一侧却没有回复，界面上会像「发了消息什么都没发生」。
    // 续聊没有用户新写的一句话，`/et` / `/ep` 这类命令不可能来自它。
    let authoring_kind = (!no_user_message)
        .then(|| extension::authoring::requested(&content))
        .flatten();
    if authoring_kind.is_some() && !deep_on {
        return fail(
            "写扩展（工具/插件）属于深度AI。先去「设置 → 深度设置」打开深度AI，再发一次。",
        );
    }

    // 扩展：只要**深度AI 开着**就扫，和工作目录/项目无关——可见性只看开关。
    // 工具和插件是全局的：全局扩展目录、安装目录和关联包，一个会话里装的东西
    // 换个项目也照样在。
    //
    // 工作目录是**数据边界**：没有它时这里照样加载扩展，只是那些真正读写文件、
    // 跑程序的动作会在执行时被 `ToolCtx::ws()` 拒掉。加载这一步不替它们挡，
    // 也不按动作类型另做分类。
    //
    // 发现错误不是致命错误：一个包写坏了不连累其他包，错误留给管理器/回复末尾。
    // 插件开关在这一步读库（`runtime::load` 里），关掉的插件动作不会进工具表。
    let project_root = state.with_db(|conn| project::dir_for_session(conn, &session_id))?;
    let project_root = project_root.map(std::path::PathBuf::from);
    let extensions_root = state.extensions_root();

    // 技能说明：判据和项目说明一样——**会话有目录就看**（项目目录优先，未分组
    // 回落设置里的工作目录），不要求门禁是 `Ready`。全局技能和项目技能在同一张
    // 清单里，项目目录同名会盖掉全局。
    //
    // 缓存键是「项目根 + 全局根」，签名把每个 `SKILL.md` 的路径/大小/mtime 都算进去：
    // 文件改了、加了、删了，下一次调用自动重扫，不用重启。`kivai_skill` 执行时
    // 不再经过 `ctx.ws()`（见 `tools::skill`）。
    let global_skills = state.skills_root();
    let skills_project_root = state
        .with_db(|conn| db::session_root_dir(conn, &session_id))?
        .map(std::path::PathBuf::from);
    let skill_tool = skills_project_root
        .as_deref()
        .and_then(|root| {
            crate::deep::tools::skill::SkillTool::discover_cached(Some(root), &global_skills)
        })
        .or_else(|| {
            // 没有项目目录时只有全局技能；一个都没有就整个工具都不装。
            crate::deep::tools::skill::SkillTool::discover_cached(None, &global_skills)
        });
    // 提示词里那份索引和工具是同一份清单，不能各扫各的。条数上限每轮现读，
    // 用户改了设置下一轮生效。项目自带的 `.agents/skills` 要不要列，由项目
    // 说明自动决定（见 `project_memory`：项目里有 `AGENTS.md` 就不列）；
    // 未分组会话没有「项目自带」这回事。
    let skill_index_max = state.with_db(|conn| Ok(crate::deep::skill_index::max_entries(conn)))?;
    // 项目记忆：这个项目是不是靠自己的 `AGENTS.md` 讲技能。项目会话每条都问一次
    // （进程内只判断一次），「有」和「没有」都留一条记录；未分组会话没有项目记忆。
    let docs_reliance = project_root
        .as_deref()
        .is_some_and(crate::project_memory::relies_on_project_docs);
    let skill_index_skip_agents = docs_reliance
        && skill_tool.as_ref().is_some_and(|tool| tool.has_agents_skills());
    let skill_index = skill_tool
        .as_ref()
        .map(|tool| tool.index(skill_index_max, skill_index_skip_agents))
        .unwrap_or_default();
    // 确实跳过了可见的 `.agents` 技能时，提示词才会补那句兜底；没有这类
    // 技能就什么都不用说。
    let skill_project_hidden = skill_index_skip_agents
        && skill_tool
            .as_ref()
            .is_some_and(|tool| tool.has_agents_skills());
    // 写草稿和读技能是两个工具：读的那个在一条技能都没有时根本不存在，而写草稿
    // 恰恰是「还没有技能」时最需要。它自己按模式滤波（Default 才可见）、按确认
    // 闸门逐次问；子 Agent 走自己的确认器，和这里无关。
    //
    // 未分组会话的工作目录只是**读**技能的地方，不是项目：写草稿时不能把它当项目根
    // （`project_root` 才是真项目，未分组为 `None`），只允许写全局。
    let mut skill_tools: Vec<Arc<dyn crate::tools::Tool>> = skill_tool
        .into_iter()
        .map(|tool| tool as Arc<dyn crate::tools::Tool>)
        .collect();
    skill_tools.push(Arc::new(crate::deep::tools::skill::SkillDraftTool::new(
        crate::deep::skills::Roots::new(skills_project_root, global_skills),
        project_root.is_some(),
    )));
    let extensions = if deep_on {
        // 旧版本把包装在工作目录/项目目录下：这一轮指到的目录里如果还有包，
        // 先复制到全局扩展目录（原目录不动），再按全局位置加载。
        let mut legacy_roots = Vec::new();
        if let Some(ws) = access.workspace() {
            legacy_roots.push(ws.root().to_path_buf());
        }
        if let Some(root) = &project_root {
            legacy_roots.push(root.clone());
        }
        Some(state.with_db(|conn| {
            for note in extension::runtime::migrate_workspace_packages(
                conn,
                &extensions_root,
                &legacy_roots,
            ) {
                eprintln!("[扩展] {note}");
            }
            extension::runtime::load(
                conn,
                Some(&extensions_root),
                &state.extension_windows,
                &state.http,
            )
        })?)
    } else {
        None
    };
    // 确认策略：按这一轮加载到的包和开关重算一次生效范围。放在建工具表之前，
    // 保证这一轮第一次 `ask` 读到的就是最新结论（上一个会话里关掉的插件不能
    // 还留着免确认）。
    if let Some(loaded) = &extensions {
        state.with_db(|conn| {
            state.extension_policy.refresh(
                conn,
                &loaded.discovery.packages,
                &loaded.enabled_plugins,
            );
            Ok(())
        })?;
    } else {
        state.extension_policy.clear();
    }
    let ext_tools = extensions
        .as_ref()
        .map(|e| e.tools.clone())
        .unwrap_or_default();
    let ext_errors = extensions
        .as_ref()
        .map(|e| e.error_messages())
        .unwrap_or_default();

    // 工具范围：在设置里那个工作目录之外，再放开两类地方——
    //
    // - 从 `mcp.json` 里**远端 stdio 服务器的脚本路径**推断出的源码目录（必要时上提
    //   到仓库根），这样 Kivai 能读改自己配的 MCP 工具；
    // - `mcp.json` 这个文件**本身**（精确文件，不连带父目录）。
    //
    // 只从**文件里的**服务器推断，不看本地 MCP 插件：插件包的目录是程序自己的，把
    // 它塞进文件作用域等于顺手把整个包开放给模型读改。
    //
    // 为什么必须在 `scan_apps` **之前**：启动应用要用 `Workspace::looks_inside`
    // 判断「这个 `.lnk` 是不是 AI 写得进去的」；范围晚一步加宽，额外根里的快捷方式
    // 就会被当成「外来的、可以启动」。这也是为什么只在 `Ready` 档加——没有工作目录
    // 时本地工具一个都不发，加了也没有意义，还会违反「关着的时候不碰深度AI 的内容」。
    //
    // `mcp_configs` 本来就要读（下面连服务器用同一份），只是往前挪了几行；
    // `tool_roots` 是纯函数，不碰池子、不碰网络。
    //
    // MCP 的判据只有一处：文件里每台远端服务器自己的 `enabled`（`load_all` 已经
    // 滤过）加上每个插件自己的开关（已经在 `enabled_plugins` 里）。`mcp.connect`
    // 不再参与，也没有总开关。
    //
    // 远端服务器来自文件；本地服务器来自「已启用、已确认」的 MCP 插件，命令在
    // 包根目录执行。`tool_roots` 只从远端配置推断，不把插件包目录带进文件作用域。
    let mcp_path = mcp::config::path(&state.db_path);
    let mcp_file = deep_on.then(|| mcp::config::load_all(&mcp_path));
    let mcp_on = mcp_file.is_some();
    let tool_roots = mcp_file
        .as_ref()
        .map(|config| mcp::config::tool_roots(&config.servers))
        .unwrap_or_default();
    let mcp_configs = match &mcp_file {
        Some(file) => state.with_db(|conn| match &extensions {
            Some(loaded) => mcp::servers::assemble(
                conn,
                &loaded.discovery.packages,
                &loaded.enabled_plugins,
                file,
            ),
            None => Ok(Vec::new()),
        })?,
        None => Vec::new(),
    };
    let access = match access {
        gate::Access::Ready(ws) => {
            let ws = ws.with_tool_scope(&tool_roots, mcp_on.then_some(mcp_path.as_path()));
            // 公共文档（扩展格式/schema/示例）是**读规则**的地方：每一轮都加进
            // 读取范围，不看深度AI 开关；写它会被 `Workspace::guard_readonly` 拒，
            // 完全权限也一样。模型写扩展前先读它，读不到才会靠猜。
            let ws = match extension::runtime::public_docs_dir() {
                Some(docs) => ws.with_readonly_roots(&[docs]),
                None => ws,
            };
            // 扩展是全局的：把全局扩展目录作为可写范围加进来（`/et` / `/ep` 的
            // 落点）。深度AI 关着时不加，同一批写操作由
            // `Workspace::guard_extension_write` 拒掉，提示词也据此少说一段。
            let ws = if deep_on {
                ws.with_extensions_root(&extensions_root)
            } else {
                ws
            };
            let ws = ws.allow_extension_authoring(deep_on);
            // 写扩展包前的硬闸：这一会话读过 `kivai_extension_doc` 才放行。
            // 标记按会话存，改档/改目录/压缩时清掉（见 `AppState`）。
            let ws = ws.with_extension_docs_read(state.extension_docs_flag(&session_id));
            gate::Access::Ready(ws)
        }
        other => other,
    };

    // 图像 / 视频模型：**必须在 `turn::prepare` 之前**解析。提示词按「这一轮工具表
    // 里到底有没有媒体工具」来说，而工具表由这一份配置决定——两边各读一次配置，
    // 就会出现「提示词说能画图、声明里却没有工具」。参考图只取**用户这一条消息的
    // 附件**：历史里的图、上一轮生成的图都不算。
    // 用户指定 `output_dir` 时的边界：就是这一轮工作目录（项目目录/全局工作目录）。
    // 门禁没到 Ready 时没有边界，默认权限下的指定路径一律按越界拒绝。
    let media_boundary = match &access {
        gate::Access::Ready(ws) => Some(ws.root().to_path_buf()),
        _ => None,
    };
    let media_runtime = Arc::new(crate::media::runtime::MediaRuntime::new(
        state.http.clone(),
        session_id.clone(),
        state.media_root(),
        state.default_media_root(),
        crate::media::storage::MediaPolicy {
            mode,
            boundary: media_boundary,
        },
        state.with_db(|conn| {
            Ok(crate::media::settings::resolve(
                conn,
                crate::media::settings::MediaRole::Image,
            ))
        })?,
        state.with_db(|conn| {
            Ok(crate::media::settings::resolve(
                conn,
                crate::media::settings::MediaRole::Video,
            ))
        })?,
        crate::speech::registry::build_hub(&state, Some(&session_id))?,
        // 续聊没有「用户这一条消息的附件」这回事，参考图为空。
        if no_user_message {
            Vec::new()
        } else {
            attachments.images.clone()
        },
    ));
    let mut media_tools = crate::media::tools::tools(media_runtime);
    // 语音转写工具和媒体工具同一个槽位：提供方和语音输入同一套选择逻辑，
    // 没有可用提供方时工具不出现（和没配图像/视频模型时生成工具不出现一致）。
    let audio_asr = crate::voice::active_service(state, Some(&session_id))?;
    if audio_asr.is_some() {
        media_tools.push(Arc::new(crate::deep::tools::audio::TranscribeAudio));
    }

    // ── 1. 准备：和基础对话走同一份（读凭据 → 落用户消息 → 命名会话 → 读历史 → 读记忆）
    // 深度这条路的能力说明由 `deep::prompt` 负责，这里不要基础层那句联网工具提示。
    //
    // 取消令牌**在 `turn::prepare` 之前**建：发送前的自动压缩也要能被 Esc 打断。
    // 用户消息在那之后、压缩之前落库（见下），所以压缩被取消时只留下这一条用户
    // 消息、不会有半截助手回复，这正是 Phase 1 要的效果。
    // 同一会话已有轮次时 `begin_generation` 会直接拒绝（不会再取消旧一轮）。
    //
    // 续聊**不能**走 `begin_generation`：那个槽位是用户那一轮的，续聊占上之后
    // 用户就没法在同一条会话里开口。续聊用后台自己建、登记在
    // `AppState::subagent_continue` 里的令牌；用户一发消息就取消它。
    let (turn_guard, cancel) = match resume_cancel {
        Some(token) => (None, token),
        None => {
            let group_key = gate::group_key(&access);
            let guard = state.begin_generation(&session_id, &group_key)?;
            // 登记之后再取消一次自动续聊：从命令入口那次取消到这里之间，
            // 续聊可能刚好抢到自己的槽位。现在用户轮次已经占住了，它不能再
            // 往同一段历史里写。
            state.cancel_subagent_continue(&session_id);
            let token = guard.cancel.clone();
            (Some(guard), token)
        }
    };
    // 完成提醒的批内计数：用户轮次、卡片选择、子 Agent 后台续聊都算「还没跑完」，
    // 排队也在内。成功收尾时再 `mark_success`（后台续聊不标成功）。
    let completion = crate::notify::CompletionGuard::new(app.clone());
    // 用户这一条**先落库，再排队/压缩**（2026-11-20）。理由和基础那条路一样：
    // 断网、按停止、甚至直接在排队里退出，用户看到的那句话都还该在会话里——
    // 否则他重开以后只剩一条孤零零的回复。放在 `begin_generation` **之后**是为了
    // 不落一条马上就会被拒（同一会话已有轮次）的消息；放在压缩之前是为了让这一轮
    // 的历史里已经有它（`compact::plan` 保留最新 4 条，所以它不会被折进摘要）。
    //
    // 后台续聊和卡片选择都没有新的用户消息，这里不写库。
    //
    // 卡片选择仍然要登记这一轮跑过的工具（用户按 Esc 后下一句要能接着做），
    // 而回放需要一个锚点：用当前最后一条消息。回放会插在它后面，正好在
    // 这一轮回答之前。后台续聊不登记，锚点留空。
    let user_message_id = if background_resume {
        String::new()
    } else if plan_choice_turn {
        state
            .with_db(|conn| db::latest_message_id(conn, &session_id))?
            .unwrap_or_default()
    } else {
        turn::save_user_message(state, &session_id, &content, &attachments)?
    };
    // 组锁 + 全局名额。拿得到就立刻开始；拿不到先告诉界面「排队中」，再等。
    // 排队期间按停止可退出（`acquire_turn_slot` 同时监听这一轮的令牌）。
    //
    // 卫兵和名额都要活到命令结束：`turn_guard` 负责从会话表里撤掉登记，
    // `_slot` 负责释放组锁和全局名额。
    let _slot = match &turn_guard {
        None => None,
        Some(guard) => match state.try_turn_slot(&guard.group_key) {
            Some(slot) => Some(slot),
            None => {
                let _ = on_event.send(StreamEvent::Queued {
                    ahead: state.queue_ahead(&guard.group_key),
                });
                Some(state.acquire_turn_slot(&guard.group_key, &cancel).await?)
            }
        },
    };
    // 停止可能恰好和「名额刚好空出来」撞在一起：拿到名额不等于用户还没按停止。
    // 再确认一次，别明明停了还去发请求。（续聊那条路没有名额，看自己的令牌。）
    if cancel.is_cancelled() {
        return fail("已中断。");
    }
    // 关窗只是藏到托盘，这一轮会在后台继续跑；托盘要能看出「还在生成」。
    // guard 在命令返回的每条路径上还原——完成、报错、取消都算。
    let _generating = crate::tray::GeneratingGuard::new(app.clone());

    // 召回用的查询向量（深度 AI 关着时 `query_vector` 内部直接返回 None，
    // 不会发出任何 embedding 请求）。续聊和卡片选择都没有新的用户问题，拿
    // 别的文字去召回只会把不相关的条目顶进上下文——`turn::resume_with_sections` 里也做了
    // 同样的决定。
    //
    // 事实层常驻这条路也**不需要**它：这一轮只注入 fact，chunk 由模型补全查询
    // 后自己调 `kivai_memory_search`，那一次的 embedding 在工具里发。
    let query_vector = if no_user_message || memory_tool_on {
        None
    } else {
        crate::embedding::query_vector(state, &content).await
    };

    // 这一轮开始时工作目录的 git 现状（分支 / 改动 / 最近提交）。只读、有超时；
    // 工作目录不是仓库、或者 git 跑不起来时什么也不加。注入的是**快照**，
    // 模型自己改过文件之后它不会自动更新——文字里明说了。
    //
    // 在拼上下文**之前**取好：上下文溢出重试时要原样再拼一次，不能第二次拿到
    // 不同的 git 快照（那会让两次请求的 system 前后不一致）；它还要在
    // `turn::prepare`/`resume` 里进入稳定分段快照（`prepare_section("git_context")`）。
    let git_section = match access.workspace() {
        Some(ws) => super::git_context::section(ws).await,
        None => None,
    };

    // 深度提示词那几段等工具表就绪后由 `finish_ctx` 补；自动压缩统一在
    // `agent::run` 循环里做（含第 0 轮溢出强制压缩），这里不再单独建第二份上下文。
    let mut ctx = if background_resume {
            // 深度这条路的能力说明由 `deep::prompt::inject` 按门禁状态自己拼，
            // 所以三个提示词开关都传 `false`（基础层不用重复交代一遍）。
            turn::resume_with_sections(
                state,
                &session_id,
                &endpoint_id,
                &model,
                false,
                false,
                false,
                git_section.as_deref(),
            )?
        } else {
            turn::prepare_with_sections(
                state,
                &session_id,
                &endpoint_id,
                &model,
                &content,
                false,
                // 媒体工具不归 `turn::prepare` 交代：深度这条路的能力说明由
                // `deep::prompt::inject`（`MEDIA_ADDON`）自己拼。
                false,
                // 深度这条路的能力说明由 `deep::prompt::inject` 按门禁状态自己拼，
                // 基础层不要再重复一句「没有本机工具」。
                false,
                &user_message_id,
                !no_user_message,
                deep_recall,
                query_vector.as_deref(),
                git_section.as_deref(),
            )?
        };
        // 卡片选择这一轮的说明只活在这里（不落库）：模型每一轮请求尾部都会看到
        // 「用户选了第 N 项」，直到这一轮结束。长期记录在计划的 `decisions` 里。
    ctx.plan_choice = plan_choice_note.clone();
    let ctx = ctx;

    // `agent::run` 会把 `ctx` 整个吃掉（它要往 messages 里追加助手消息和工具结果），
    // 而下面整理记忆还要用同一份凭据——所以在 move 之前留一份。
    // `api_key` 是个短字符串，克隆它比把 `TurnContext` 拆成几个参数传清楚得多。
    let (protocol, base_url, api_key) = (ctx.protocol, ctx.base_url.clone(), ctx.api_key.clone());
    // `agent::run` 会把 `ctx` 吃掉；抽取要用的注入清单先克隆一份。
    // 深度这条路同样只允许模型改动它这一轮看见的 D#。
    //
    // 工具按需召回的 fact / chunk 会在回合结束后并进来（见 `recall_log`）：
    // 抽取模型要能更正/删除这一轮看见过的任何一条，而不只是常驻事实。
    let mut injected_deep = ctx.injected_deep.clone();
    // 常驻层里的 fact 已经摆在上下文里了，工具结果里不再重复返回它们。
    // 只有 `FactsOnly` 时 `injected_deep` 才是纯事实清单；工具没挂的那两条路
    // 传空集合（工具根本不存在，这份集合没人用）。
    let baseline_fact_ids: HashSet<String> = if memory_tool_on {
        injected_deep.iter().map(|m| m.id.clone()).collect()
    } else {
        HashSet::new()
    };
    let recall_log = super::tools::memory::RecallLog::default();

    // 覆盖已有文件时，旧内容备份到哪儿：**Kivai 自己的数据目录旁边**
    // （`%APPDATA%\com.kivai\app\backups\`），不在用户的工作目录里。
    //
    // 为什么不放工作目录：那是用户的工程目录。聊天过程中往那儿丢一堆
    // `20261016-…-报告.md`，等于替他制造垃圾——他下次翻自己的项目就得先分辨
    // 哪些是自己的。备份是 Kivai 的账，就该待在 Kivai 的地方。
    //
    // 目录**不在这里建**（懒建，第一次真备份时由 `fs_write::backup` 建）：
    // 从来没覆盖过任何文件的用户，不该在自己数据目录里多出一个空文件夹。
    //
    // 取不到上级目录时给的是**空路径**（`unwrap_or_default`），不是某个相对路径：
    // 空路径建不出目录 ⇒ 备份失败 ⇒ 拒绝覆盖。这是 fail-closed 的方向——
    // 退回到 `"backups"` 这种相对路径的话，它会落到进程的当前目录上，
    // 而那是哪儿取决于用户怎么启动的这个程序。（实际上取不到上级目录是不可能的：
    // `db_path` 一定是数据目录里那个绝对路径。）
    let backup_dir = state
        .db_path
        .parent()
        .map(|d| d.join("backups"))
        .unwrap_or_default();

    // 回滚用的检查点：和 `backups/` 同级，放在 Kivai 自己的数据目录里。
    // `None` 时（理论上取不到上级目录才可能）循环就不记检查点——`AgentEnv` 里
    // 那一个字段本来就是「有就给，没有就算了」。
    let checkpoints: Option<Arc<dyn crate::agent::CheckpointSink>> = state
        .db_path
        .parent()
        .map(|d| Arc::new(DeepCheckpoints { root: d.join("checkpoints") }) as _);

    // 能启动哪些应用：**跑循环之前扫一次**（`kivai_launch_app` 用）。
    // 为什么扔进 `spawn_blocking`、为什么只有 `Ready` 档才扫、扫不动时为什么是空名单
    // ——全在 [`scan_apps`] 上。
    let apps = scan_apps(&access).await;

    // ── 2. 跑循环（取消令牌在上面、自动压缩之前就建好了）
    let _ = on_event.send(StreamEvent::Started {
        message_id: db::new_id(),
    });

    // 联网运行时：和本地工具**并列**的一层。开关只决定「挂不挂这两个工具」，
    // 查不查由模型在对话里自己决定（它是许可，不是命令）。
    //
    // 「对话模型是不是在本机跑」得单独查一次——`turn::prepare` 不回报这个。
    // 它只影响「没配提炼器时要不要让对话模型自己判断这句该不该查」：
    // 本地模型跑一次分类要好几秒，不值得（见 `web::decide`）。
    let chat_local = state
        .with_db(|conn| {
            Ok(db::get_endpoint(conn, &endpoint_id)?
                .is_some_and(|e| crate::provider::is_local_base(&e.base_url)))
        })
        .unwrap_or(false);
    let web = web_enabled.unwrap_or(false).then(|| {
        Arc::new(crate::web::WebRuntime::new(
            &state,
            crate::web::ChatCreds {
                llm: crate::web::Llm {
                    protocol,
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    model: model.clone(),
                },
                local: chat_local,
            },
            cancel.clone(),
        ))
    });

    // MCP：配置**每条消息读一次**（就在上面推断工具范围那里，这里用的是同一份）。
    // 深度AI 关着的时候这里是空列表；总开关关着、插件开关关着、插件没确认过，
    // 也都在上面那份列表里被剔掉了。
    //
    // 远端配置在数据目录的 `mcp.json` 里，不是库里；界面是「开元工具 → MCP」里的
    // 配置工具（内置包 `kivai_mcp_config`，靠 `mcp.manage` 能力拿到桥）。本地服务器
    // 来自插件包自己的清单，不写进这个文件，只有 `env` 的用户覆盖写在
    // `localServers` 里。有没有这个文件都正常：没有就是「一台远端都没配」。
    //
    // 连不上不报错给前端：每台的失败进 `report.errors`，最后作为回复末尾的一句说明
    // 交出去。**一台挂了不连累本地工具，也不连累别的服务器**（见 `mcp::pool`）。
    let pool = mcp::pool::McpPool::connect(mcp_configs, &state.http, &cancel).await;
    let mcp_report = pool.report().clone();
    let mcp_tools = pool.tools();

    // `local` 的判据仍然是 [`Access::tools_sent`]：只有 `Ready` 那一档有完整的本地
    // 工具。MCP 那一边和工作目录无关——没有工作目录时 `ToolSet::new(false, mcp_tools)`
    // 就是用户定的那个层级。唯一的例外是下面那个「按引用读附件」的小工具：它读的是
    // 会话里存的附件正文、不碰磁盘，所以在没有工作目录时单独挂上（见 `with_attachment_read`）。
    // 联网工具的构造**只有 `crate::web::tools::tools` 一处**：基础对话开着联网时
    // 用的是同一份东西。这里只决定挂不挂——看的是上面那个运行时在不在，而不是
    // 再读一遍开关（两者一旦不同步，就会出现「提示词说能联网、声明里却没有工具」）。
    let web_tools = web
        .as_ref()
        .map(|w| crate::web::tools::tools(w.clone()))
        .unwrap_or_default();
    // ── 计划：只给深度AI 的父轮次 ──
    //
    // `workspace_id` 存的是这一轮**实际用的工作区**（项目目录/全局目录）快照；
    // 以后做 worktree 时，同一项目下的会话会各落在一个子工作区里，靠项目 id
    // 是推不出这件事的。没有工作目录时存 `None`，不存哨兵——计划本身不依赖
    // 工作区，只是记下「拆计划时人在哪儿」。
    let workspace_id = access
        .workspace()
        .map(|_| crate::deep::gate::group_key(&access));
    let plan_runtime = if deep_on {
        Some(Arc::new(super::plan::PlanRuntime::new(
            state,
            app.clone(),
            session_id.clone(),
            workspace_id,
        )))
    } else {
        None
    };
    // 权限档在**拼表时**就生效：仅可查看下写/命令/终端/UI 动作、MCP 工具都不进
    // 这张表，模型根本看不到它们。**扩展动作例外**：声明随时可读，仅可查看下也
    // 照样进表；执行时由 `run_tool` 按动作自己的 `required_mode` 拒绝不够档的
    // 调用（判据仍然是 `Tool::required_mode` 一处）。
    let toolset = ToolSet::new(access.tools_sent(), mcp_tools)
        .with_ext(ext_tools)
        .with_skills(skill_tools)
        .with_web(web_tools)
        .with_media(media_tools)
        // 长期记忆检索：只读、不要工作目录，所以不受权限档/工作目录影响。
        // 放在 `activation.prepare` **之前**，让按需加载的体量估算把它算进去。
        // 2026-12-05 起它属于按需组 `memory`：不加载时只留一条组索引。
        .with_memory(if memory_tool_on {
            super::tools::memory::tools(
                state,
                cancel.clone(),
                baseline_fact_ids,
                recall_log.clone(),
            )
        } else {
            Vec::new()
        })
        .with_mode(mode);

    // 计划 / 外部任务 / 扩展文档：能力型工具，2026-12-05 起都进按需组。
    //
    // 必须在 `activation.prepare` 和 `retain_active` **之前**挂上：组索引和
    // 「已加载的组还算不算数」都从这一份表里出，晚挂一步就会把上一轮加载过的
    // 组当成不存在、每轮重载一次。
    let relay_runtime: Option<Arc<crate::relay::RelayRuntime>> =
        if deep_on && state.relay.is_enabled() {
            Some(Arc::new(state.relay.access(&session_id, web.is_some())))
        } else {
            None
        };
    let toolset = if plan_runtime.is_some() {
        toolset.with_plan(vec![Arc::new(super::tools::plan::PlanTool)])
    } else {
        toolset
    };
    let toolset = if relay_runtime.is_some() {
        toolset.with_relay(vec![
            Arc::new(super::tools::relay::RelayDispatch),
            Arc::new(super::tools::relay::RelayStatus),
            Arc::new(super::tools::relay::RelayRespond),
        ])
    } else {
        toolset
    };
    // 扩展文档按需读（C 阶段）：只在深度AI 开着、而且这一轮确实有工具时挂。
    // 没有工具时挂它会让 `ToolSet::is_empty()` 永远为假，
    // `NO_TOOLS_HEADER` 那句「这一轮你手里没有任何工具」就被一个只能读文档的
    // 工具打脸了。
    let toolset = if deep_on && !toolset.is_empty() {
        toolset.with_docs(vec![Arc::new(super::tools::extension_doc::ExtensionDocTool)])
    } else {
        toolset
    };

    // 按需加载：档位 + 这一轮的实际工具量决定要不要启用。
    //
    // 先按「全部常驻」估一次，再把会话的加载状态挂上去。`prepare` 是**每轮都调**
    // 的，但 Auto 只会从关升到开，不会在会话中途降回去——降回去会改工具数组，
    // 把 Ollama 的前缀缓存整段打掉（见 `tools::catalog` 模块文档）。
    let toolset = {
        let specs = toolset.specs();
        let eligible = specs.len();
        let chars = crate::tools::catalog::specs_chars(&specs);
        // 深度AI 关着时按「关闭」跑：本机工具照常全量发出，但不出现索引和
        // `kivai_load`（见 `tools::catalog::effective`）。库里存的档位不动，
        // 重新打开深度AI 后照旧生效。
        let tool_loading = crate::tools::catalog::effective(
            deep_on,
            state.with_db(|conn| Ok(settings::tool_loading(conn)))?,
        );
        let activation = state.tool_activation(&session_id);
        activation.prepare(
            tool_loading,
            crate::tools::catalog::auto_should_defer(chars, ctx.context_window, eligible),
        );
        let mut toolset = toolset.with_activation(activation);
        let mut meta_tools: Vec<Arc<dyn crate::tools::Tool>> = Vec::new();
        if toolset.deferred() {
            meta_tools.push(Arc::new(super::tools::load::LoadTools));
            // 用户这一轮明确要看浏览器页面时，直接把 browser 组装上：否则模型会先
            // 调一次 `kivai_load`，白多一个来回，而它这一轮本来就知道要用。
            if crate::deep::tools::page::user_asked(&content) {
                let _ = toolset.activate(&["browser".to_string()]);
            }
            toolset.retain_active();
            // 重启/压缩后内存里的加载状态是空的；上一段对话里真正用过的工具组
            // 先按回放/历史装回来。否则模型凭历史直接调用时会在轮内自动装组，
            // 工具数组和系统头在两次请求之间变一次，把上一轮末尾的缓存前缀断掉。
            let history_tools: Vec<&str> = ctx
                .messages
                .iter()
                .filter_map(|m| m.tool_calls.as_ref())
                .flatten()
                .map(|call| call.name.as_str())
                .collect();
            toolset.restore_history_groups(&history_tools);
        }
        // 取回工具在有工具时就挂上：本轮已定稿的轮次会及时落库，新会话第一轮
        // 中途也能取回。挂在 meta 上，子 Agent 的 `restricted_to` 会把它清掉。
        if !toolset.is_empty() {
            meta_tools.push(Arc::new(crate::tools::ReadToolResult::new(
                state.archives(&session_id, true),
                crate::domain::ToolSource::Deep,
            )));
        }
        if !meta_tools.is_empty() {
            toolset = toolset.with_meta(meta_tools);
        }
        // 技能索引和工具表同源；放在最后挂，免得被上面重建的表丢掉。
        toolset
            .with_skill_index(skill_index)
            .with_skill_project_hidden(skill_project_hidden)
    };

    // ── 子 Agent：主模型手里的两件编排工具 ──
    //
    // 只挂在**在建项目**的会话上（用户 2026-11-14 定的：普通/未分组会话没有这个功能），
    // 而且深度AI 关着时一件都不挂——功能跟开关走，界面上那个图标也是。
    //
    // 定义在这里读一次，整轮用这份快照：这一轮里用户改了配置，影响的是下一次，
    // 不会出现「前半轮按旧配置、后半轮按新配置」。派活时 `run_child` 还会再读一次
    // 定义（它是那一次运行的唯一真相），快照只用来解析名字和拼名单。
    //
    // 名单 = 这个项目**应用**到的全局定义，不是「属于项目」的定义。
    let subagents = if deep_on {
        match state.with_db(|conn| project::active_id_for_session(conn, &session_id))? {
            Some(project_id) => state
                .with_db(|conn| subagent_defs::list_for_project(conn, &project_id))?
                .into_iter()
                .filter(|d| d.enabled)
                .collect::<Vec<_>>(),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    // 父轮「真有什么」交给子 Agent 做收窄：名字必须是这一轮**能直接调用**的，
    // 不能是「名字在表里、但组还没加载」的那种——子 Agent 没有 `kivai_load`，
    // 拿到一个调不到的工具只会浪费一轮去试。
    let toolset = if subagents.is_empty() {
        toolset
    } else {
        let availability = ParentAvailability {
            names: toolset
                .names()
                .into_iter()
                .filter(|n| toolset.is_active(n))
                .collect(),
            web: toolset.is_active("kivai_web_search") || toolset.is_active("kivai_web_fetch"),
            media: toolset.is_active("kivai_generate_image")
                || toolset.is_active("kivai_generate_video")
                || toolset.is_active("kivai_generate_speech"),
            skill: toolset.is_active("kivai_skill"),
        };
        toolset.with_supervisor(vec![
            Arc::new(supervisor::tools::ListSubagents::new(subagents.clone())),
            Arc::new(supervisor::tools::SpawnSubagent::new(
                SubagentRuntime::from_state(state),
                subagents.clone(),
                session_id.clone(),
                endpoint_id.clone(),
                model.clone(),
                mode,
                availability,
                app.clone(),
                // 续聊沿用这一轮的联网结论：后台没有界面可读。
                web_enabled.unwrap_or(false),
            )),
        ])
    };

    // 没有工作目录、但深度AI 开着：附件正文已经随引用进了上下文，模型得有个
    // 工具去取全文。它读 `message_files` 里的附件、不碰磁盘，所以不归工作目录管；
    // 有工作目录时不用它（`with_attachment_read` 自己会忽略），完整读取已经在内。
    // `Off` 档在上面就被拒了，走到这里的只有 `NoWorkspace` / `Broken`。
    //
    // 放在工具表**全部定稿之后**：这一轮本来就有的那些「有工具才挂」的东西
    // （扩展文档、结果取回）不该因为多了这一个附件读取就凭空多出来——那会让一次
    // 纯附件对话也多背两份声明。
    let toolset = if deep_on && !access.tools_sent() {
        toolset.with_attachment_read()
    } else {
        toolset
    };

    // 这一轮到底发没发工具出去：下面认「不支持工具调用」时要用。
    // **不能只看 `Access`**：MCP 工具和扩展动作都可能在没有工作目录时照常发出去。
    // 认错一次的后果是把一个正常工作的模型记进那份「用不上工具调用的模型」名单，
    // 而那个名单用户在界面上删不掉（见 `reply_note`）。
    // 钉住「这一轮记不记得记忆工具」的两个来源一致：`memory_tool_on` 决定挂不挂，
    // `memory_count` 是挂上之后的可见数量。记忆工具只读，权限档不会把它过滤掉；
    // 按需加载只把它从 `specs()` 里拿走，不影响这个计数。
    debug_assert_eq!(toolset.memory_count() > 0, memory_tool_on);
    let tools_sent = !toolset.is_empty();

    // 「本轮全部允许」已经由 `begin_generation` 按会话重置：新一轮从逐次确认开始。
    // 续聊走的是 `resume_cancel` 分支，**不**碰用户那一轮的旗标——它自己的
    // confirmer 用的是独立旗标（没有 `with_session`），根本走不到那个值。

    // 闸门的「怎么问」这一半。**在这儿新建**（不是 `AppState` 上的字段）——
    // 「本轮都允许这类」的授权活在这个对象里，所以它天然不跨轮：用户下一条消息
    // 会新建一个，上一条的授权跟着这个对象一起没了。
    let confirmer = FrontendConfirmer::new(&state, &on_event)
        .with_session(&session_id)
        .with_mode(mode);
    // 这一轮的产出先攒在这里。工具执行时还不知道助手消息 id（正文生成完才有），
    // 所以它们只往缓冲里投草稿，下面落库时再统一带上 id。
    let outputs = OutputBuffer::new();
    // 浏览器页面只读：**只有这一轮用户消息明确提到浏览器/网页时**才给。
    //
    // 判据只有 `page::user_asked` 一处（用户 2026-10-29 定的）。不满足时给 `None`，
    // `kivai_read_page` 会明确告诉模型「这一轮用户没有要求你看」。后台和内部模型调用
    // （做梦、压缩、联网循环、扩展 UI 转发）走的是别的入口，`ctx.page` 恒为 `None`——
    // 「不主动看」是结构上成立的，不是靠提示词自觉。
    // 续聊没有「用户这一句要求看页面」可判，给 `None`；读页面仍然只能由用户
    // 明确开口触发。
    let page = (!background_resume && crate::deep::tools::page::user_asked(&content))
        .then_some(&state.browsers as &dyn crate::tools::PageSource);
    // 浏览器控制：**只有完全权限**才把通道递进去。`kivai_browser` 的
    // `required_mode` 已经是 Full（工具表里默认/仅可查看看不到它），这里是第二道
    // 保险：就算哪天工具表的过滤漏了，工具内部拿到的也是 `None`，直接拒绝。
    // 和 `page` 不是一回事：读页面要不要用户明示，和能不能驱动浏览器，分开判。
    //
    // 续聊同样不给：那一轮没有人在屏幕前看着浏览器，模型只该做「根据子 Agent
    // 的结果接着说」这件事，而不是替用户点按钮。
    let browser = (mode == PermissionMode::Full && !background_resume)
        .then_some(&state.browsers as &dyn crate::tools::BrowserControl);
    // 续聊没有用户可问：完全权限照旧放行（那是用户的长期授权），其余一律拒绝，
    // 由模型自己绕路或在回复里说明。
    // 这个会话读过哪些文件：`kivai_read_file` 的重复读取去重和压缩后重新摆
    // 文件内容都靠它。按会话存，跨轮存在（`AppState::read_state`）。
    let read_state = state.read_state(&session_id);
    // 附件正文在库里，但工具不碰数据库：这里给一个只在**当前会话**里查的来源。
    // 续聊/计划选择同样给：它们的历史里也带着附件引用，模型可能要继续读。
    let attachment_source = SessionAttachmentSource {
        state,
        session_id: &session_id,
    };
    let background = FullOnlyConfirmer::new(mode);
    let confirmer_ref: &dyn crate::tools::confirm::Confirmer = if background_resume {
        &background
    } else {
        &confirmer
    };
    let turn_sink = (!background_resume).then(|| {
        crate::commands::ToolTurnSink::new(state, &session_id, &user_message_id)
    });
    let summary_sink = crate::commands::SessionSummarySink::new(state, &session_id);
    let env = agent::AgentEnv {
        confirmer: confirmer_ref,
        backup_dir: &backup_dir,
        checkpoints: checkpoints.clone(),
        // 后台任务住在 `AppState` 上，跨轮存活；退出时 `lib.rs` 会统一收掉。
        background_tasks: Some(&state.commands),
        // 收工前的自动验证：只有深度AI 的父轮次有。基础对话/子 Agent 都没有。
        verify: Some(Arc::new(super::verify::Verifier::default())),
        apps: &apps,
        tools: &toolset,
        // 深度循环里编出来的工具名按深度AI 记（基础那条路是 Web）。
        default_source: crate::domain::ToolSource::Deep,
        outputs: Some(&outputs),
        plan: plan_runtime
            .as_deref()
            .map(|rt| rt as &dyn crate::plan::PlanAccess),
        relay: relay_runtime
            .as_deref()
            .map(|rt| rt as &dyn crate::relay::RelayAccess),
        page,
        browser,
        mode,
        turn_sink: turn_sink.as_ref().map(|sink| sink as &dyn agent::TurnSink),
        summary_sink: Some(&summary_sink),
        read_state: Some(read_state.as_ref()),
        attachments: Some(&attachment_source),
        // 没有可用的识别提供方时是 `None`；引擎本身是惰性的，真正载入
        // 模型发生在第一次识别（已经在阻塞的解析线程里）。
        ocr: crate::ocr::active_service(state)?,
        audio_asr: audio_asr.clone(),
    };

    // `/et` / `/ep`：这一轮不只是普通对话，还要告诉模型扩展包的格式、类型和落点。
    // 只有 `Ready`（真的有工作目录）时才加——别的档位一个文件工具都没有，
    // 加了也只会让模型以为它能写包。落点是**全局扩展目录**：包装一次，所有会话
    // 和项目都看得见，不写进工作目录。同样在重试前只算一次。
    let authoring_section = authoring_kind
        .filter(|_| access.workspace().is_some())
        .map(|kind| extension::authoring::guide(&extensions_root, kind));

    // 深度AI 的提示词在**这里**拼，不在循环里：循环是中立层，服务不了别的那一层。
    // 它和 `toolset` 读的是同一份清单——「你手里有什么」和真正发出去的工具不会分家。
    // 权限档一起传进去：提示词只说这一档**实际**允许的事，不拿文字补门禁。
    //
    // 做成闭包是为了溢出重试（下面 `outcome` 之后那段）：重试必须拿到和第一次
    // 完全同形的上下文，只把过大的历史换成压缩后的版本。
    let finish_ctx = |mut ctx: turn::TurnContext| -> turn::TurnContext {
        // 轮内加载新工具组后，系统头必须跟着重拼，否则工具数组变了、头里却没有
        // 新工具的索引行，下一发和下一轮都会在工具段/头内分叉。闭包持有自己的
        // 克隆：工具目录状态是会话级的 `Arc`，循环里能看到最新值。
        let access_refresh = access.clone();
        let toolset_refresh = toolset.clone();
        let subagents_refresh = subagents.clone();
        let authoring_refresh = authoring_section.clone();
        let render_prompt: Arc<
            dyn Fn(crate::prompt_layout::SystemPrompt) -> (String, Option<String>, usize)
                + Send
                + Sync,
        > = Arc::new(move |mut prompt| {
            prompt.extend(super::prompt::section_parts(
                &access_refresh,
                &toolset_refresh,
                mode,
            ));
            let mut roster_tokens = 0;
            if let Some(section) = supervisor::tools::prompt_section(&subagents_refresh) {
                roster_tokens = crate::tokens::approx_tokens(&section);
                prompt.push_spaced(crate::prompt_layout::Section::Subagents, &section);
            }
            if let Some(section) = &authoring_refresh {
                prompt.push_spaced(crate::prompt_layout::Section::AuthoringGuide, section);
            }
            let (head, tail) = prompt.render_split();
            (head, (!tail.is_empty()).then_some(tail), roster_tokens)
        });
        let (head, tail_note, roster_tokens) = render_prompt(ctx.prompt.clone());
        ctx.roster_tokens = roster_tokens;
        if let Some(first) = ctx.messages.first_mut()
            && first.role == "system"
        {
            first.content = head;
        }
        ctx.tail_note = tail_note;
        let base_prompt = ctx.prompt.clone();
        ctx.refresh_prompt = Some(Arc::new(move || {
            let (head, tail, _) = render_prompt(base_prompt.clone());
            (head, tail)
        }));
        ctx
    };
    let ctx = finish_ctx(ctx);

    // 只在 `KIVAI_PROMPT_DUMP=<目录>` 时落盘；默认什么都不做。
    let dump_label = format!(
        "deep-{mode:?}-{}",
        if access.workspace().is_some() { "ws" } else { "nows" }
    );
    crate::prompt_layout::dump_if_enabled(&ctx.prompt, &dump_label);

    // 能力缓存：上一次真实请求已经证明这个模型不能聊天时，这一轮不再撞一遍。
    // 和基础那条路同一份记录、同一套判据（见 `chat_capability`）——两条路对
    // 「这个模型到底能不能聊」不能各说各的。
    //
    // 检查放在**发请求前**、循环外面：深度这条路没有「不带工具再试一次」的回退
    // （工具是它的本体），所以缓存命中时直接交出上一次的服务商原话。
    // 能力缓存的键要在 `ctx` 被 move 进 `agent::run` 之前留一份。
    let (cap_protocol, cap_base_url) = (ctx.protocol, ctx.base_url.clone());
    let cached_failure = crate::chat_capability::failure(&cap_base_url, cap_protocol, &model);
    let cached_hit = cached_failure.is_some();
    let mut outcome = match cached_failure {
        Some(message) => agent::AgentOutcome::cached_failure(message),
        None => {
            // 自动会话压缩统一在 `agent::run` 每条请求前做（含第 0 轮溢出强制压缩）；
            // 这里拿不到更多信息，也不再需要二次复核。
            agent::run(
                &state.http,
                ctx,
                &model,
                access.workspace(),
                &env,
                &on_event,
                cancel.clone(),
            )
            .await
        }
    };

    // **每一轮收尾都要关**：stdio 服务器是子进程，不关的话它不会因为这一轮结束
    // 而自己消失（`kill_on_drop` 只在对象析构时生效，而那些 Arc 还被 `toolset` 和
    // 轨迹之类的地方借过）。放在保存和发事件之前也无妨——它不碰数据库。
    pool.shutdown().await;

    // 用户按了中断。provider 中断时返回 Ok，所以这里得单独认——理由同
    // `send_message` 里那一段：半截回答不能被当成完整回答。
    let cancelled = cancel.is_cancelled();

    // 记下这一轮的结论（和基础那条路共用同一份缓存）：成功也记；失败只记
    // 「这个模型不能聊天」那一类，Key/余额/限流/网络问题下一轮照常再试。
    // 被缓存挡下的那一轮不重复记，否则提示会一层层叠上去。
    if !cached_hit {
        if outcome.error.is_none() {
            crate::chat_capability::record_success(&cap_base_url, cap_protocol, &model);
        } else if outcome.error_kind == FailureKind::ModelUnavailable
            && let Some(msg) = outcome.error.as_deref()
        {
            crate::chat_capability::record_failure(&cap_base_url, cap_protocol, &model, msg);
        }
        // 临时或配置类的失败：不记，下一轮照常再试。
    }

    // ── 3. 收尾：无论成败，已经跑出来的东西都要保住
    //
    // 落库放在发事件**前面**：前端收到 Done/Failed 之后会重新从库里读一遍
    // （那边就是这么收尾的），先发事件的话它会读到一份还没有这条消息的库。
    //
    // 正文为空时 `save_assistant` 什么都不做，轨迹也就跟着没落库。这是**沿用**
    // 不是疏忽：空正文的助手消息会在界面上留下一条空气泡，而 `App.tsx` 那条
    // 「一个字都没吐出来」的提示正是靠「库里没有助手消息」判断的。
    // 代价是「只调了工具但一个字没说，然后失败了」这一轮重开界面后轨迹就没了——
    // 所以下面那种情况必须发 `Failed` 事件，别让它无声无息。
    // 另一条「这个模型用不上工具」的路子，表现完全不同：服务商不报错，它照常 200，
    // 只是**没把 `tools` 翻译成 tool_calls**，于是模型按训练时的模板把调用写进了正文
    // （见 `provider::text_shaped_tool_call` 上那段实测原文）。
    //
    // 归宿和 400 那条一样：记进名单 + 给用户一句能照着做的话。区别只是**证据**——
    // 那边是服务商自己说不行，这边是我们从它的输出里认出来的。所以措辞留了余地。
    //
    // 没带工具的那一轮（`tools_sent` 为假）不算：那时候正文里出现这种形状只能说明
    // 模型在胡说，它压根没有工具可用，不值得记进名单。
    //
    // 和上面那条**并列但不同类**的是 `text_tool_result`：那一段结果不是工具给的。
    // 它**不进名单**（`state.mark_unsupported`）——这一轮的 `tool_calls` 是空的，
    // 从「它没调」推不出「它不会调」；而那个名单用户在界面上删不掉，误伤进去就出不来了。
    let unsupported_tools =
        tools_sent && outcome.error.as_deref().is_some_and(provider::tools_unsupported);
    // 两条都要 `tools_sent`：没带工具出去的一轮里，正文写成什么样都推不出模型的能力。
    // `text_tool_call` 这一条 2026-10-16 补上的——**它原来只看「正文里有没有那形状」**，
    // 于是「工作目录没设、模型照着老习惯写了一次调用」也会把一个正常模型记进名单，
    // 而那份名单用户在界面上删不掉。
    if unsupported_tools || (tools_sent && outcome.text_tool_call.is_some()) {
        // 记进「这个模型不支持工具调用」。前端下次切到它时会显示出来，
        // 不用每发一条消息就重跑一遍「请求 → 400 → 提示」。
        state.mark_unsupported(crate::state::ToolScope::Deep, &endpoint_id, &model);
    }

    // 项目靠自己的 `AGENTS.md` 讲技能时，Kivai 没有索引兜底：模型按说明里的
    // 名字找不到技能，就是项目文档最可能写错的地方。同一会话只提醒一次。
    let skill_docs_hint = match missing_skill_from_docs(&outcome) {
        Some(name) if docs_reliance && state.warn_skill_docs_once(&session_id) => {
            Some(crate::project_memory::missing_skill_hint(&name))
        }
        _ => None,
    };

    // 这一轮该在**回复末尾**告诉用户的话（分组见 [`reply_note_with_tools`]）。传的是
    // **真正发出去的工具**（含扩展和 MCP）、MCP 的连接结果、扩展没加载成的条目，
    // 不是从 `Access` 反推。
    let note = reply_note_with_tools(
        &outcome,
        unsupported_tools,
        &access,
        needs_computer,
        tools_sent,
        &mcp_report,
        &ext_errors,
        skill_docs_hint,
        toolset.mcp_count(),
        toolset.web_count(),
    );

    // 报错只报服务商原话，不再附加「去设置里改用途 / 换对话模型」那类提示文案；
    // 「所以你现在该干什么」在上面那句 note 里。
    let error = outcome.error.clone();

    // 说明**缀在正文末尾一起落库**（用户 2026-10-16 定的落点）。
    //
    // 为什么不能只挂横幅：上面那几情形都挂在一条会被库里内容顶掉的空气泡上
    // （见 `App.tsx` 里那段说明），而横幅活不过一次重开——用户恰恰是重开之后才会
    // 照着那句话去换模型、去设置里指定工作目录。
    //
    // 空正文时 `save_assistant` 本来什么都不做；缀上这句话之后它就有东西可存了，
    // 于是「400 一句解释，重开就没了」变成「对话框里留着一句能照着做的话」。
    let mut text = outcome.text.clone();
    if let Some(n) = &note {
        text.push_str(n);
    }
    // 正文为空、但这一轮产出了媒体时，补一句再落库（和基础那条路同一个兜底，
    // 判据和文案都在 [`turn::media_output_note`]）。否则「只调工具、一个字没说」
    // 的那一轮图/视频入口重开就没了。
    if text.trim().is_empty()
        && let Some(n) = turn::media_output_note(&outcome.traces, &outcome.images)
    {
        text = n.to_string();
    }

    // 缀在正文末尾的说明也要进段落：界面按 `segments` 渲染，只加在 `text` 上
    // 会让这句「重开之后才看到」的提示永远显示不出来。
    if let Some(tail) = text.strip_prefix(outcome.text.as_str())
        && !tail.trim().is_empty()
    {
        match outcome.segments.last_mut() {
            Some(MessageSegment::Text { text: last }) => last.push_str(tail),
            _ => outcome.segments.push(MessageSegment::Text {
                text: tail.to_string(),
            }),
        }
    }

    let elapsed_ms = turn_started.elapsed().as_millis() as u64;
    let turn_meta = (if cancelled {
        crate::domain::TurnMeta::stopped(elapsed_ms)
    } else if let Some(msg) = error.as_deref() {
        crate::domain::TurnMeta::failed(Some(msg.to_string()), Some(elapsed_ms))
    } else if outcome.stats.is_none() || text.trim().is_empty() {
        crate::domain::TurnMeta::failed(
            Some("这一轮没有产生任何内容。".into()),
            Some(elapsed_ms),
        )
    } else {
        crate::domain::TurnMeta::done(elapsed_ms)
    })
    .with_rounds(outcome.rounds);
    let saved = turn::save_assistant(
        &state,
        &session_id,
        Some(&endpoint_id),
        &model,
        &text,
        Some(&outcome.thinking),
        outcome.stats.as_ref(),
        // 轨迹为空时给 `None` 而不是 `Some(&[])`：后者会在库里存下一个 `[]`，
        // 读回来是个非 null 的空数组，界面上会多一个「看了 0 个文件」的空块。
        (!outcome.traces.is_empty()).then_some(outcome.traces.as_slice()),
        (!outcome.segments.is_empty()).then_some(outcome.segments.as_slice()),
        // 这一轮工具截/读回来的图。它们已经随请求发给了模型，这里落库是为了
        // 用户事后能看见「它到底看了什么」。
        &outcome.images,
        Some(&turn_meta),
    )?;

    // ── 工具回放与归档登记 ──
    //
    // 每一轮真执行过的调用都落库：没正常收尾的标 `incomplete=1` 等下一句接着做
    // 时回放；正常收尾的进归档，每个完成轮在自己的预算内原文回放，超出的更早
    // API 轮只留元数据（按句柄取回）。正常收尾还要清掉更早的未完成链。
    //
    // 后台续聊（`resume`）不登记：它没有新的用户消息，也不代表用户这一轮跑完。
    // 卡片选择是用户做的决定，这一轮跑过的工具照样要登记（锚点是卡片出现前
    // 的最后一条消息）。被停但一个工具都没跑成时不插空行——之前那段未完成的
    // 链仍然留着。
    if !background_resume {
        let incomplete = turn_meta.status != "done" || saved.is_none();
        if let Err(e) = state.with_db(|conn| {
            db::finish_tool_turn(
                conn,
                &session_id,
                &outcome.tool_turn_row_id,
                !incomplete,
            )
        }) {
            eprintln!("[回放] 工具链收尾失败：{e}");
        }
    }

    // ── 产出落库 ──
    //
    // 挂在**刚落库的那条助手消息**上，这样列表里能跳回来说这句话的那一轮。正文
    // 为空时 `save_assistant` 没落东西，id 就是 `None`——产出照样保留，只是没法
    // 「回到对话」（界面那边按 `messageId` 有没有来判断）。
    //
    // 落库前再确认一次文件还在：模型登记之后、循环结束之前，用户完全可能把那个
    // 文件挪走。列表里不该留下点开才报错的死链。
    let drafts = outputs.drain();
    if !drafts.is_empty() {
        let message_id = saved.as_ref().map(|m| m.id.clone());
        state.with_db(|conn| {
            for d in &drafts {
                if !std::path::Path::new(&d.path).exists() {
                    continue;
                }
                db::upsert_output(
                    conn,
                    &session_id,
                    message_id.as_deref(),
                    d.kind,
                    &d.title,
                    d.summary.as_deref(),
                    &d.path,
                    &d.path_key,
                )?;
            }
            Ok(())
        })?;
    }

    if !cancelled {
        match &error {
            Some(msg) => {
                let _ = on_event.send(StreamEvent::Failed {
                    message: msg.clone(),
                    finish: outcome.finish,
                });
            }
            // 循环没有轮数上限（见 `agent` 模块文档），所以「正常收工」只有一种：
            // 模型不再调工具，把最终回答交出来。`Done` 里的统计是各轮相加的总账。
            None => match outcome.stats {
                Some(stats) if !text.trim().is_empty() => {
                    let _ = on_event.send(StreamEvent::Done {
                        stats,
                        finish: outcome.finish,
                    });
                    // 只有用户真的会看到新内容的那一轮才算「完成」；后台续聊不提醒。
                    if !background_resume && saved.is_some() {
                        completion.mark_success(&session_id);
                    }
                }
                // 每一轮成功都会写一份统计，所以正常收工时它必然有值。真走到这里
                // 说明循环一次都没跑成，或者一个字都没留下；统一按失败报给界面，
                // 让过程头显示原因。
                Some(_) | None => {
                    let _ = on_event.send(StreamEvent::Failed {
                        message: "这一轮没有产生任何内容。".into(),
                        finish: outcome.finish,
                    });
                }
            },
        }
    }

    // 被用户中断时不整理记忆——半截对话提炼出来的东西没意义（同 `send_message`）。
    //
    // `note` 非空也要跳过——两组的理由是一样的：**这一轮的正文里有不可信的东西**。
    // 有工具那三句：一条是编的（假的文件清单、或者一串模板）。没有工具那两档：
    // 模型可能照旧编了一份目录，或者正在反问用户要路径——那两句都不该被沉淀成记忆
    // （记忆是跨会话的，「他的工作目录是…」这类假路径一旦进去，就得靠用户自己去面板里删）。
    // 少整理一轮不丢东西：整理只看最近 12 条消息，下一轮还会把这几条一起看进去。
    if !cancelled && error.is_none() && note.is_none() {
        // 技能评审和记忆整理**互不相干**：它看的是工具轨迹，不读记忆库，所以可以
        // 和整理并发，不必排队。信号不够（工具调得太少、这一轮已经写过草稿）时
        // `spawn` 直接返回，不产生任务、不花 token。
        //
        // 只在深度AI 开着时评：技能面板本身跟总开关联动，关着时后台写出来的草稿
        // 用户根本看不见，只会变成一份没人审的垃圾。
        if deep_on {
            skill_review::spawn(
                app.clone(),
                state.db.clone(),
                state.http.clone(),
                state.skills_root(),
                protocol,
                base_url.clone(),
                api_key.clone(),
                model.clone(),
                skill_review::ReviewInput {
                    session_id: session_id.clone(),
                    message_id: saved.as_ref().map(|m| m.id.clone()),
                    user_text: content.clone(),
                    final_text: outcome.text.clone(),
                    traces: outcome.traces.clone(),
                },
            );
        }
        // 整理完成（含 flush）之后，`spawn_organize` 自己会触发做梦。这里不能
        // 紧接着 spawn：那一行是异步的，实际会和整理并发，梦境看不到这一轮刚
        // 落下的日常行。
        // 把这一轮工具按需召回的条目并进抽取的可操作清单。不并进 system prompt：
        // 上下文里原本只有常驻事实，回退重拼时也不该凭空多出几条。
        recall_log.merge_into(&mut injected_deep);
        spawn_organize(
            state.db.clone(),
            state.http.clone(),
            session_id,
            protocol,
            base_url.clone(),
            api_key.clone(),
            model.clone(),
            injected_deep,
        );
    } else {
        // **跳过也要留痕**。原来这里什么都不做，digest 停在上一轮，面板上照样
        // 写着「上次整理 · 新增 0 条」——而这一轮压根没跑。三个跳过条件在数据上
        // 分不开，用户就没法判断「是没什么可记的」还是「这一轮没轮到整理」。
        let why = if cancelled {
            "这一轮被你中断了，半截对话提炼出来的东西没意义"
        } else if error.is_some() {
            "这一轮出错了，生成的内容可能不完整"
        } else {
            "这一轮的正文里有不可信的痕迹（模型编了工具调用或结果），那部分不该沉淀成记忆"
        };
        record_organize_skipped(&state.db, why);
    }

    Ok(())
}

/// 当前会话的文本附件来源：`kivai_read_file(attachment=...)` 的唯一取数口。
///
/// 工具层只拿 `AttachmentSource`，不拿数据库句柄；会话 id 在这里钉死，模型
/// 编出来的 id 也跨不到别的会话（`db::attachment_text` 里有 JOIN）。
struct SessionAttachmentSource<'a> {
    state: &'a AppState,
    session_id: &'a str,
}

impl crate::tools::AttachmentSource for SessionAttachmentSource<'_> {
    fn read(
        &self,
        id: &str,
    ) -> std::result::Result<Option<crate::tools::AttachmentText>, crate::deep::policy::ToolFailure>
    {
        let stored = self
            .state
            .with_db(|conn| db::attachment_text(conn, self.session_id, id))
            .map_err(|e| {
                crate::deep::policy::ToolFailure::failed(format!("读附件时出错：{e}"))
            })?;
        Ok(stored.map(|f| crate::tools::AttachmentText {
            name: f.name,
            mime: f.mime,
            bytes: f.bytes,
            truncated: f.truncated,
            content: f.content,
        }))
    }

    fn read_audio(
        &self,
        id: &str,
    ) -> std::result::Result<Option<crate::tools::AttachmentAudio>, crate::deep::policy::ToolFailure>
    {
        let stored = self
            .state
            .with_db(|conn| db::attachment_audio(conn, self.session_id, id))
            .map_err(|e| {
                crate::deep::policy::ToolFailure::failed(format!("读音频附件时出错：{e}"))
            })?;
        Ok(stored.map(|f| crate::tools::AttachmentAudio {
            name: f.name,
            mime: f.mime,
            bytes: f.bytes,
            duration_ms: f.duration_ms,
            path: std::path::PathBuf::from(f.path),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::confirm::{AskKind, AutoScope, GrantKey};

    /// 造一个「什么事都没有」的一轮，测试各自改自己关心的那个字段。
    fn outcome(set: impl FnOnce(&mut agent::AgentOutcome)) -> agent::AgentOutcome {
        let mut o = agent::AgentOutcome {
            text: "工作目录里有 readme.txt 和 sub/。".into(),
            thinking: String::new(),
            segments: Vec::new(),
            stats: None,
            finish: crate::domain::FinishReason::Unknown,
            traces: Vec::new(),
            text_tool_call: None,
            text_tool_result: None,
            error: None,
            error_kind: crate::error::FailureKind::Other,
            images: Vec::new(),
            tool_turn_row_id: String::new(),
            rounds: 0,
        };
        set(&mut o);
        o
    }

    fn text_call(tool: &str) -> agent::TextToolCall {
        agent::TextToolCall {
            tool: tool.into(),
            excerpt: r#"{"name": "kivai_list_dir", "arguments": {"path": "C:\\…\\目录"}}"#.into(),
        }
    }

    fn fake_result(tool: &str) -> agent::FakeToolResult {
        agent::FakeToolResult {
            tool: tool.into(),
            excerpt: r#"{"result": {"tool": "kivai_list_dir", "status": "ok"}}"#.into(),
        }
    }

    fn skill_trace(summary: &str) -> crate::domain::ToolTrace {
        crate::domain::ToolTrace {
            id: "call-1".into(),
            name: "kivai_skill".into(),
            arguments: r#"{"action":"read","name":"deploy"}"#.into(),
            outcome: crate::domain::ToolOutcome::Failed,
            summary: summary.into(),
            duration_ms: 0,
            source: crate::domain::ToolSource::Deep,
            artifact: None,
            output_path: None,
            diff: None,
        }
    }

    #[test]
    fn only_a_missing_name_is_a_project_doc_problem() {
        // 按名字找不到：认出来，名字也带出来。
        let miss = outcome(|o| o.traces.push(skill_trace("没有叫「deploy」的技能。")));
        assert_eq!(missing_skill_from_docs(&miss).as_deref(), Some("deploy"));

        // 同名冲突、文件不在、其它动作失败都不是「文档里的名字不存在」。
        for summary in [
            "「deploy」有多个同名技能，内容还不一样，没法替你挑一个：",
            "技能目录里没有「skills/deploy/SKILL.md」。",
            "read 需要 name（技能名）或 path（技能里的文件）。",
        ] {
            let other = outcome(|o| o.traces.push(skill_trace(summary)));
            assert!(
                missing_skill_from_docs(&other).is_none(),
                "不该把这条当成文档问题：{summary}"
            );
        }
    }

    /// 一个有工作目录的门禁状态（`Ready`）——「这一轮带着工具出去」的那一档。
    ///
    /// `Workspace::new` 要 canonicalize，所以得有个真目录。用完不删也不碍事
    /// （就一个空目录，和 `prompt` 那边的测试一个做法）。
    fn ready() -> Access {
        let p = std::env::temp_dir().join("kivai-deep-cmd-test-ws");
        std::fs::create_dir_all(&p).unwrap();
        Access::Ready(super::super::paths::Workspace::new(&p).unwrap())
    }

    /// 没工具的那两档，测试里写全。
    fn no_workspace() -> Access {
        Access::NoWorkspace
    }

    /// 一切正常的一轮**一个字都不添**。
    ///
    /// 这条是这一组里最要紧的：误添的后果是每一条读文件的回答末尾都挂着一句
    /// 「刚才那个可能是假的」，用户很快就会学会无视它——那才是真出事的时候
    /// 最糟的处境。
    #[test]
    fn a_clean_round_gets_no_note() {
        assert!(reply_note(&outcome(|_| {}), false, &ready(), false).is_none());
        // 带了工具、真跑过的一轮也一样
        let mut o = outcome(|_| {});
        o.traces.push(crate::domain::ToolTrace {
            id: "c1".into(),
            name: "kivai_list_dir".into(),
            arguments: r#"{"path": "C:\\x"}"#.into(),
            outcome: crate::domain::ToolOutcome::Ok,
            summary: "目录：C:\\x".into(),
            duration_ms: 1,
            source: crate::domain::ToolSource::Deep,
            artifact: None,
            output_path: None,
            diff: None,
        });
        assert!(reply_note(&o, false, &ready(), false).is_none());
        // **有工具的这一档不看 `needs_computer`**：用户问的是文件的事、工具也在，
        // 这一轮正常跑完了——没有什么要交代的。
        assert!(reply_note(&o, false, &ready(), true).is_none());
    }

    /// 服务商说这个模型不支持工具调用：换模型那句话要落在回复里。
    ///
    /// 后面那半句（**不是**这个 400 就不添）同样重要：`tools_unsupported` 是字符串
    /// 匹配，认错的方向必须安全——一句跟工具无关的报错，用户看到的是它自己的原因，
    /// 不该被我们塞一句「你的模型不支持工具调用」指到错的方向。
    #[test]
    fn only_a_tools_400_gets_the_swap_models_note() {
        let o = outcome(|o| o.error = Some("400 Unrecognized request argument supplied: tools".into()));
        let n = reply_note(&o, true, &ready(), false).expect("认出来了就该说一句");
        assert!(n.starts_with("\n\n---"), "要和模型自己的话分开：{n}");
        assert!(n.contains("不支持工具调用"), "{n}");
        assert!(n.contains("换一个"), "得给出路：{n}");

        let other = outcome(|o| o.error = Some("402 余额不足".into()));
        assert!(
            reply_note(&other, false, &ready(), false).is_none(),
            "不是工具的事，别乱指路"
        );
    }

    /// 模型把调用写成了正文：那段模板要连原文一起落到回复里。
    ///
    /// 原文必须带上：这一轮的正文里那串模板已经被摘掉了（见 `agent::run`），
    /// 用户不看这一句就永远不知道它到底写了什么。
    #[test]
    fn a_text_shaped_call_lands_in_the_reply_with_its_excerpt() {
        let o = outcome(|o| o.text_tool_call = Some(text_call("kivai_list_dir")));
        let n = reply_note(&o, false, &ready(), false).expect("认出来了就该说一句");
        assert!(n.contains("kivai_list_dir"), "{n}");
        assert!(n.contains("arguments"), "得把原文给用户看：{n}");
        assert!(n.contains("换一个支持 function calling 的模型"), "{n}");
    }

    /// 模型编了一份工具结果：要点破，而且点破的话得和那段假清单纯在同一个地方。
    #[test]
    fn a_faked_result_is_called_out_in_the_reply() {
        let o = outcome(|o| o.text_tool_result = Some(fake_result("kivai_list_dir")));
        let n = reply_note(&o, false, &ready(), false).expect("认出来了就该说一句");
        assert!(n.contains("不是工具给的"), "得点破它：{n}");
        assert!(n.contains("status"), "得带上它写出来的原文：{n}");
        assert!(n.contains("重新问一次"), "得给出路：{n}");
    }

    /// **没带工具出去的那一轮，不许说「这个模型不支持工具调用」。**
    ///
    /// 2026-10-16 定下来的：工具都没发出去，从「它没调成」推不出「它不会调」——
    /// 而那份名单在界面上删不掉，冤枉进去就出不来了。这一档该说的是状态
    /// （没有工作目录）＋ 去哪儿解决，不是让用户换个模型。
    ///
    /// 两档都测：没设工作目录，和设了但那个目录打不开。
    #[test]
    fn without_tools_the_model_is_never_blamed() {
        for (access, want) in [
            (no_workspace(), "指定工作目录"),
            (
                Access::Broken {
                    path: r"C:\没了\目录".into(),
                    source: gate::WorkspaceSource::Setting,
                },
                "重新选一个",
            ),
        ] {
            // 模型照着自己想调的样子写了一次调用——这是它**想**调，不是它不会调
            let o = outcome(|o| o.text_tool_call = Some(text_call("kivai_list_dir")));
            let n = reply_note(&o, false, &access, false).expect("写出来了就该点破");

            assert!(n.contains("编的"), "没工具的时候那就是编的：{n}");
            assert!(n.contains("kivai_list_dir"), "得指名道姓：{n}");
            assert!(
                !n.contains("不支持工具调用") && !n.contains("换一个支持 function calling"),
                "工具都没发出去，凭什么说它不会用：{n}"
            );
            assert!(n.contains(want), "得说清为什么没有工具、去哪儿解决：{n}");
        }
    }

    /// 目录打不开的时候，那句交代里要**点名是哪一个**。
    ///
    /// 只说「工作目录有问题」的话，用户还得自己去设置里猜是哪一个、是不是被删了。
    #[test]
    fn a_broken_workspace_notice_names_it() {
        let o = outcome(|_| {});
        let n = reply_note(
            &o,
            false,
            &Access::Broken {
                path: r"C:\被删掉的目录".into(),
                source: gate::WorkspaceSource::Setting,
            },
            true,
        )
            .expect("用户问的是文件的事，得交代一句");
        assert!(n.contains("被删掉的目录"), "{n}");
    }

    /// **不相关的一轮一个字都不添**，哪怕这一档没有工具。
    ///
    /// 「今天天气怎么样」不该被塞一句工作目录的事——那种噪声会教会用户无视这类说明，
    /// 而这类说明恰恰是要紧的时候（他真问了文件）才该被看见的。
    #[test]
    fn an_unrelated_round_gets_nothing_even_without_a_workspace() {
        let o = outcome(|_| {});
        assert!(
            reply_note(&o, false, &no_workspace(), false).is_none(),
            "他没问文件，也没编工具痕迹"
        );

        // 但用户**问的**是文件的事时，同一轮就要添（`needs_computer` 是前端那份判据）
        let n = reply_note(&o, false, &no_workspace(), true).expect("他在问文件的事");
        assert!(n.contains("指定工作目录"), "{n}");
    }

    /// 三个都命中时只取一个，而且取**最具体的**那个：正文里那段假清单比
    /// 「你该换个模型」更急（用户正盯着它看）。
    ///
    /// 实际上它们互斥（一个来自 `Err`，两个来自 `Ok` 那条路），这条测试钉的是
    /// 「哪天有人改了那边的分支，这里不会变成两段话叠在一起」。
    #[test]
    fn only_one_note_is_ever_added() {
        let o = outcome(|o| {
            o.text_tool_result = Some(fake_result("kivai_read_file"));
            o.text_tool_call = Some(text_call("kivai_list_dir"));
            o.error = Some("400 tools is not supported".into());
        });
        let n = reply_note(&o, true, &ready(), false).unwrap();
        assert!(n.contains("kivai_list_dir"), "模板调用那条排在最前：{n}");
        assert_eq!(
            n.matches("\n\n---\n\n").count(),
            1,
            "只许有一条分隔线，也就是只许有一段话：{n}"
        );

        // 没有工具的那两档也一样只添一段：模型写出痕迹 + 用户问的是文件的事，
        // 两个信号同时命中，结果是一段（点破 ＋ 为什么没有工具），不是两段叠着
        let n = reply_note(&o, true, &no_workspace(), true).unwrap();
        assert_eq!(n.matches("\n\n---\n\n").count(), 1, "{n}");
    }

    // ─────────────────── 确认框（闸门的「怎么问」那一半）───────────────────

    /// 一个用完就删的临时库 + 从它建起来的 `AppState`。
    ///
    /// 这里**真的开一个库**（而不是造个假的）：`open_confirm` / `resolve_confirm`
    /// 走的是 `AppState` 上那几个字段，绕开它就等于没测。
    ///
    /// 库放在**每测一个的临时目录**里（不是直接扔在 `%TEMP%`）：`mcp.json` 的位置
    /// 是「数据库文件旁边」，直接扔 `%TEMP%` 的话所有测试共用同一个 `%TEMP%\mcp.json`，
    /// 并行跑起来会互相写对方的放行规则。
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("kivai-deep-cmd-{tag}-{}", db::new_id()));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            Self(dir.join("kivai.db"))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn app_state(tag: &str) -> (TempDb, AppState) {
        let tmp = TempDb::new(tag);
        let s = AppState::new(tmp.0.clone()).expect("建临时 state");
        (tmp, s)
    }

    /// 一个收事件的 `Channel`，以及收在哪儿。
    fn events() -> (
        Channel<StreamEvent>,
        std::sync::Arc<Mutex<Vec<StreamEvent>>>,
    ) {
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let ch = Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Json(s) = body
                && let Ok(e) = serde_json::from_str::<StreamEvent>(&s)
            {
                sink.lock().map(|mut v| v.push(e)).ok();
            }
            Ok(())
        });
        (ch, seen)
    }

    fn ask_brief() -> Ask {
        Ask {
            summary: "新建文件：E:\\工作\\报告.md（12 B，2 行）".into(),
            preview: "# 报告\n".into(),
            existing: None,
            kind: AskKind::Create,
            grant: Some(RoundGrant {
                key: GrantKey::Scope("files".into()),
                label: "本轮都允许所有文件改动",
            }),
            persist: None,
            scope: Some(AutoScope::KivaiWrite),
        }
    }

    /// 后台续聊的确认器：**完全权限**是用户的长期授权，照旧放行；别的档位没有
    /// 可问的人，一律拒绝（fail-closed）。
    #[tokio::test]
    async fn background_continuation_only_lets_full_permission_through() {
        let brief = ask_brief();
        let cancel = CancellationToken::new();

        let full = FullOnlyConfirmer::new(PermissionMode::Full);
        assert!(
            full.ask("kivai_write_file", &brief, &cancel).await.unwrap(),
            "完全权限就是「不再问」，续聊不该比用户亲自发消息时更窄"
        );

        for mode in [PermissionMode::Default, PermissionMode::ReadOnly] {
            let c = FullOnlyConfirmer::new(mode);
            assert!(
                !c.ask("kivai_write_file", &brief, &cancel).await.unwrap(),
                "没有人在屏幕前，{mode:?} 下不能默认放行"
            );
        }
    }

    /// 媒体生成那一档：**没有 grant、没有 persist、没有 scope**，所以框里不会出现
    /// 按接入点或按模型的放行按钮；但它照样吃「完全权限」和「本轮全部允许」。
    fn media_brief() -> Ask {
        Ask {
            summary: "它想用「Agnes」的 agnes-image-2.1-flash 生成一张图片。".into(),
            preview: "发往：「Agnes」的 `agnes-image-2.1-flash`\n\n提示词：\n一只猫".into(),
            existing: None,
            kind: AskKind::Media,
            grant: None,
            persist: None,
            scope: None,
        }
    }

    /// 一个「跑命令」那一档的 brief：**放行粒度是程序名**（`GrantKey::Program`）。
    fn cmd_brief(program: &str) -> Ask {
        Ask {
            summary: format!("运行命令：{program} build\n程序：C:\\tools\\{program}.exe"),
            preview: format!("{program} build"),
            existing: None,
            kind: AskKind::Run,
            grant: Some(RoundGrant {
                key: GrantKey::Program(program.to_string()),
                label: "本轮都允许这个程序",
            }),
            persist: None,
            scope: Some(AutoScope::KivaiCommand),
        }
    }

    /// 一个**没有 `grant`** 的 brief：本版只有 `focus_window` 这一档走得通
    /// （而且它根本不经过确认框），但 `FrontendConfirmer` 的「不给本轮放行」
    /// 机制还要能用——它是 `Ask::grant` 为 `None` 时那条路唯一的守卫。
    fn no_grant_brief() -> Ask {
        Ask {
            summary: "写文件：C:\\tmp\\a.txt".into(),
            preview: "x".into(),
            existing: None,
            kind: AskKind::Create,
            grant: None,
            persist: None,
            scope: Some(AutoScope::KivaiWrite),
        }
    }

    /// 一个 MCP 工具那一档的 brief：本轮按这个工具放行，也允许「总是允许这个工具」
    /// （两条的 key 都是线上名）。
    fn mcp_brief(rule: &str) -> Ask {
        Ask {
            summary: format!("调用外部工具：{rule}"),
            preview: "{}".into(),
            existing: None,
            kind: AskKind::Mcp,
            grant: Some(RoundGrant {
                key: GrantKey::Scope(rule.to_string()),
                label: "本轮都允许这个工具",
            }),
            persist: Some(rule.to_string()),
            scope: Some(AutoScope::McpCall),
        }
    }

    fn write_mcp_json(state: &AppState, text: &str) {
        std::fs::write(mcp::config::path(&state.db_path), text).expect("写 mcp.json");
    }

    /// 等界面上出现**第 `answered + 1` 个**确认框，然后替用户点一下。
    ///
    /// 走的是事件这条路（不是直接摸 `AppState` 内部的那个槽）：前端拿到的 id 就是
    /// 从事件里来的，所以这样测出来的「id 从哪来、怎么回去」和真机上是同一条。
    /// 轮询是测试里的偷懒——生产代码里没有这一套（那边是 `oneshot`，不用轮询）。
    ///
    /// 按**序号**找而不是按「最新那条」找：一个测试里连着放两个框的时候，第一个框的
    /// id 还在事件列表里躺着，抓「最新」会一把抓回已经答过的那个——而那一下会
    /// 静默地什么都不做（槽已经空了），于是第二个框一直没人答，测试挂在超时上，
    /// 报出来的错和真正的原因差着十万八千里。
    async fn answer_confirm_after(
        seen: &std::sync::Arc<Mutex<Vec<StreamEvent>>>,
        answered: usize,
        state: &AppState,
        verdict: Verdict,
    ) {
        for _ in 0..200 {
            let id = seen.lock().ok().and_then(|v| {
                v.iter()
                    .filter_map(|e| match e {
                        StreamEvent::ToolConfirm { id, .. } => Some(id.clone()),
                        _ => None,
                    })
                    .nth(answered)
            });
            if let Some(id) = id {
                assert!(
                    state.resolve_confirm(&id, verdict),
                    "界面发回去的 id 应该认得：{id}"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("一直没等到第 {} 个确认框", answered + 1);
    }

    /// 只答一个框的场合（绝大多数）：就是上面那个的第 0 个。
    async fn answer_next_confirm(
        seen: &std::sync::Arc<Mutex<Vec<StreamEvent>>>,
        state: &AppState,
        verdict: Verdict,
    ) {
        answer_confirm_after(seen, 0, state, verdict).await;
    }

    /// 用户点「允许这一次」→ 工具放行，而且框里给的是**绝对路径 + 完整内容**。
    #[tokio::test]
    async fn allowing_once_lets_the_tool_through() {
        let (_tmp, state) = app_state("allow");
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let cancel = CancellationToken::new();
        let brief = ask_brief();

        let (ok, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            answer_next_confirm(&seen, &state, Verdict::Allow)
        );
        assert_eq!(ok.unwrap(), true, "点了允许还要被拒");

        let got = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let StreamEvent::ToolConfirm {
            name,
            summary,
            preview,
            ..
        } = got.first().expect("至少发了一条事件").clone()
        else {
            panic!("第一条事件必须是确认框：{got:?}");
        };
        assert_eq!(name, "kivai_write_file");
        // 这两行就是用户会看到的那两行：路径得是绝对的（能在资源管理器里对上），
        // 内容得是完整的（他确认的是这份，落盘的也是这份）
        assert!(summary.contains("E:\\工作\\报告.md"), "{summary}");
        assert_eq!(preview, "# 报告\n");
    }

    /// 用户点「拒绝」→ 工具**不放行**（拒绝的话由 `policy` 去说，见那边的测试）。
    #[tokio::test]
    async fn denying_does_not_let_the_tool_through() {
        let (_tmp, state) = app_state("deny");
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let brief = ask_brief();
        let cancel = CancellationToken::new();

        let (ok, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            answer_next_confirm(&seen, &state, Verdict::Deny)
        );
        assert_eq!(ok.unwrap(), false);
    }

    /// **「本轮都允许这类」之后，同一类不再弹框，而且连事件都不发。**
    ///
    /// 「不发事件」是要紧的：发了一起的话界面上会再弹一次框，用户上一句刚说过
    /// 「这类别问了」——而他学到的会是「这个框可以无脑点允许」。
    #[tokio::test]
    async fn allowing_the_round_stops_asking_about_that_kind() {
        let (_tmp, state) = app_state("round");
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let brief = ask_brief();
        let cancel = CancellationToken::new();

        let (first, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            answer_next_confirm(&seen, &state, Verdict::AllowRound)
        );
        assert_eq!(first.unwrap(), true);

        // 第二次（同一类）：直接过，不等、不发事件
        let second = asker.ask("kivai_write_file", &brief, &cancel).await;
        assert_eq!(second.unwrap(), true);
        let n_events = seen.lock().map(|v| v.len()).unwrap_or_default();
        assert_eq!(n_events, 1, "放行过的那一类不该再弹一次：{n_events} 条事件");
    }

    /// **媒体生成和别的档一样吃放行**（用户 2026-10-31 定）。
    ///
    /// 以前它是唯一「每次都问」的档，完全权限和「本轮全部允许」都跳过不了。
    /// 现在默认仍然弹框，但这两条捷径照样适用；同时它没有按工具/持久的放行按钮。
    #[tokio::test]
    async fn media_follows_full_permission_and_round_allow() {
        let (_tmp, state) = app_state("media-shortcuts");
        let (tx, seen) = events();
        let cancel = CancellationToken::new();
        let brief = media_brief();

        // 完全权限：不弹、不发事件。
        let full = FrontendConfirmer::new(&state, &tx).with_mode(PermissionMode::Full);
        let ok = full.ask("kivai_generate_image", &brief, &cancel).await;
        assert_eq!(ok.unwrap(), true, "完全权限下媒体生成也该直接放行");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            0,
            "被捷径放行时不该发确认事件"
        );

        // 「本轮全部允许」：同样不弹。
        state.set_auto_approve("test", true);
        let normal = FrontendConfirmer::new(&state, &tx).with_session("test");
        let ok = normal.ask("kivai_generate_image", &brief, &cancel).await;
        assert_eq!(ok.unwrap(), true, "本轮全部允许下媒体生成也该直接放行");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            0,
            "被捷径放行时不该发确认事件"
        );

        // 没有任何放行：仍然真的弹框，且媒体档没有按工具/持久的放行按钮。
        state.set_auto_approve("test", false);
        let normal = FrontendConfirmer::new(&state, &tx).with_session("test");
        let (ok, ()) = tokio::join!(
            normal.ask("kivai_generate_image", &brief, &cancel),
            answer_next_confirm(&seen, &state, Verdict::Allow)
        );
        assert_eq!(ok.unwrap(), true);

        let got = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let StreamEvent::ToolConfirm {
            kind,
            can_grant,
            can_remember,
            ..
        } = got
            .iter()
            .find(|e| matches!(e, StreamEvent::ToolConfirm { .. }))
            .expect("没有放行时媒体生成必须发确认框")
            .clone()
        else {
            unreachable!()
        };
        assert_eq!(kind, "media");
        assert!(!can_grant, "媒体档不该有按接入点的本轮放行");
        assert!(!can_remember, "媒体档不该有「总是允许」");
    }

    /// **放行是按程序名记的：点了「本轮都允许」跑 cargo，不等于放行 git。**
    ///
    /// 这一条是「本轮都允许」在这一档上全部的意义。按 `AskKind::Run` 一档记的话，
    /// 用户点的那一下会变成「这一轮**所有**命令都随便跑」——可他心里想的是
    /// 「别再为 cargo 问我了」。而这一档恰恰是最经不起这个误解的：`git commit`、
    /// `git push` 和 `cargo check` 落在同一个 `AskKind` 上，能量却差得远。
    ///
    /// 三个动作缺一不可：放行之后 cargo 不再问、git 照问、**而且 git 那一次真的
    /// 又发了一条事件**（不是「界面看着没弹但后端悄悄放了」）。
    #[tokio::test]
    async fn granting_cargo_does_not_grant_git() {
        let (_tmp, state) = app_state("program-grant");
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let cancel = CancellationToken::new();
        let cargo = cmd_brief("cargo");
        let git = cmd_brief("git");

        // ① 用户对 cargo 点「本轮都允许」
        let (first, ()) = tokio::join!(
            asker.ask("kivai_run_command", &cargo, &cancel),
            answer_confirm_after(&seen, 0, &state, Verdict::AllowRound)
        );
        assert_eq!(first.unwrap(), true);

        // ② cargo 再来：不问，连事件都不多发一条
        let second = asker.ask("kivai_run_command", &cargo, &cancel).await;
        assert_eq!(second.unwrap(), true, "放行过的程序不该再被拦");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            1,
            "放行过 cargo 之后，cargo 不该再弹框"
        );

        // ③ git 来了：**同一个工具、同一个 `AskKind`，只有程序名不同** —— 要问
        let (third, ()) = tokio::join!(
            asker.ask("kivai_run_command", &git, &cancel),
            answer_confirm_after(&seen, 1, &state, Verdict::Deny)
        );
        assert_eq!(third.unwrap(), false, "放行 cargo 不该把 git 也放行");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            2,
            "git 必须问第二次"
        );
    }

    /// **`grant: None` 不给「本轮都允许」**：用户点了也一样，下一回照问。
    ///
    /// 本版的工具都有 grant key（写两档按类别、跑命令按程序名），所以这条路径
    /// 现在没有工具会走；但它是 `FrontendConfirmer` 的机制，MCP 那类「每次都得问」
    /// 的服务器工具会用到它。守它的就是这一个字段——后端照它决定记不记账，
    /// 界面照它决定画不画那个按钮，同一份判据。
    ///
    /// 所以这里故意用一个**用户会去点「本轮都允许」**的走法：就算他点了，也不生效。
    #[tokio::test]
    async fn a_brief_without_a_grant_key_is_asked_again() {
        let (_tmp, state) = app_state("no-grant");
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let cancel = CancellationToken::new();
        let brief = no_grant_brief();

        let (first, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            answer_confirm_after(&seen, 0, &state, Verdict::AllowRound)
        );
        assert_eq!(first.unwrap(), true, "这一次还是允许了的");

        let (second, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            answer_confirm_after(&seen, 1, &state, Verdict::Deny)
        );
        assert_eq!(second.unwrap(), false, "没有 grant key 的一档不该被记住");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            2,
            "两次都得弹框"
        );
    }

    /// 用户按了 Esc（或者开了新一轮）→ **不算允许，也不算拒绝**，而且说清是「中断」。
    ///
    /// 「不算拒绝」是有讲究的：这一句是回灌给模型的。听到「你没允许」它会去解释
    /// 「为什么需要你允许」（用户根本不是这个意思，他是不想等了）；听到「中断」
    /// 它才知道该收工。
    #[tokio::test]
    async fn cancelling_while_waiting_reads_as_an_interruption() {
        let (_tmp, state) = app_state("cancel");
        let (tx, _seen) = events();
        // 等一个月：这一轮只可能被取消叫醒，不可能是超时
        let asker = FrontendConfirmer::with_wait(&state, &tx, Duration::from_secs(30 * 24 * 3600));
        let brief = ask_brief();
        let cancel = CancellationToken::new();
        let c = cancel.clone();

        let (r, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                c.cancel();
            }
        );
        let e = r.expect_err("中断不能算放行");
        assert!(matches!(e, super::super::policy::ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("中断"), "{}", e.message());

        // 收工之后那个框必须已经被清掉：留着的话，用户过一会儿点「允许」会落到
        // 一个没人在等的槽上（`resolve_confirm` 会认下来，然后什么都不会发生）。
        assert!(
            !state.resolve_confirm("随便一个 id", Verdict::Allow),
            "槽该是空的"
        );
    }

    /// 一直没人点 → 超时**按拒绝**处理，说清是「没等到」。
    ///
    /// 等超时是这一组里唯一会「什么都不发生」的结局，所以它最容易被写成「那就放行吧」。
    /// 这里钉住方向：没等到 = 没允许。
    #[tokio::test]
    async fn waiting_too_long_is_a_no() {
        let (_tmp, state) = app_state("timeout");
        let (tx, _seen) = events();
        let asker = FrontendConfirmer::with_wait(&state, &tx, Duration::from_millis(30));
        let brief = ask_brief();
        let cancel = CancellationToken::new();

        let e = asker
            .ask("kivai_write_file", &brief, &cancel)
            .await
            .expect_err("没等到回应不能算放行");
        assert!(matches!(e, super::super::policy::ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("没等到"), "{}", e.message());
    }

    /// 界面没了（事件发不出去）→ 立刻拒，**不许傻等**。
    ///
    /// 事件发不出去时那个 `oneshot` 永远不会有回应，等下去只有超时一条路——而这一等
    /// 就是五分钟，中间用户看到的是「停止按钮一直在转」。
    ///
    /// 这里造一个「发就报错」的 `Channel`：`Channel::send` 的返回值就是那个回调的
    /// 返回值（`tauri::ipc::Channel::send` 直接 `(self.inner.on_message)(data)`），
    /// 所以真机上「webview 没了」和这个假货走的是同一个分支。
    #[tokio::test]
    async fn a_dead_frontend_fails_immediately() {
        let (_tmp, state) = app_state("dead");
        let tx: Channel<StreamEvent> = Channel::new(|_| {
            Err(tauri::Error::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "界面没了",
            )))
        });

        // 等一个月：这一轮只能是「发不出去」那条路收的工，不可能是超时
        let asker =
            FrontendConfirmer::with_wait(&state, &tx, Duration::from_secs(30 * 24 * 3600));
        let brief = ask_brief();
        let cancel = CancellationToken::new();
        let e = asker
            .ask("kivai_write_file", &brief, &cancel)
            .await
            .expect_err("问不出去就不能动东西");
        assert!(matches!(e, super::super::policy::ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("没有执行"), "{}", e.message());
    }

    // ────────────── 跨轮放行（「总是允许这个工具」）──────────────
    //
    // 这一组测的是**文件**那一档：规则写在 `mcp.json` 的 `permissions.allow` 里，
    // 换一轮（新的 `FrontendConfirmer`）之后还生效。和「本轮都允许」的区别正在这里
    // ——那个换一句话就没了，这个得去改文件。

    /// 文件里**已经写着**这条规则 → 连框都不弹。
    ///
    /// 用户手改 `mcp.json` 加一条，效果必须和点按钮一模一样：两种写法进的是同一份
    /// 名单，没有第二条真值。
    #[tokio::test]
    async fn a_rule_already_in_the_file_skips_the_dialog() {
        let (_tmp, state) = app_state("mcp-pre");
        write_mcp_json(
            &state,
            r#"{
  "mcpServers": { "demo": { "command": "npx" } },
  "permissions": { "allow": ["mcp__demo__echo"] }
}"#,
        );
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let cancel = CancellationToken::new();

        let ok = asker
            .ask("mcp__demo__echo", &mcp_brief("mcp__demo__echo"), &cancel)
            .await;
        assert_eq!(ok.unwrap(), true, "写在文件里的放行没生效");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            0,
            "放行过的不该再弹框——连事件都不发"
        );

        // 精确匹配：长得像的另一条不许蹭这个放行
        let asker = FrontendConfirmer::with_wait(&state, &tx, Duration::from_millis(30));
        let e = asker
            .ask("mcp__demo__echo2", &mcp_brief("mcp__demo__echo2"), &cancel)
            .await
            .expect_err("没写进名单的那条必须问，而且这里没人答");
        assert!(e.message().contains("没等到"), "{}", e.message());
    }

    /// 点「总是允许这个工具」→ 写进文件；**下一轮**（新的确认者）连框都不弹。
    ///
    /// 「下一轮」在这里是用一个新对象表示的（和真机一样：一轮一个）；这不是模拟，
    /// 而是这个东西跨轮生效的定义——它活下来只有文件一条路。
    #[tokio::test]
    async fn always_allow_writes_the_rule_and_survives_into_the_next_turn() {
        let (_tmp, state) = app_state("mcp-always");
        write_mcp_json(&state, r#"{"mcpServers": {"demo": {"command": "npx"}}}"#);
        let (tx, seen) = events();
        let cancel = CancellationToken::new();
        let brief = mcp_brief("mcp__demo__echo");
        let asker = FrontendConfirmer::new(&state, &tx);

        let (first, ()) = tokio::join!(
            asker.ask("mcp__demo__echo", &brief, &cancel),
            answer_confirm_after(&seen, 0, &state, Verdict::AllowAlways)
        );
        assert_eq!(first.unwrap(), true);

        // 那个框得**给得出这个按钮**（`canRemember`），否则用户根本点不到
        let got = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let StreamEvent::ToolConfirm {
            can_grant,
            grant_label,
            can_remember,
            kind,
            ..
        } = got.first().expect("至少发了一条事件").clone()
        else {
            panic!("第一条事件必须是确认框：{got:?}");
        };
        assert!(can_grant, "MCP 工具要给「本轮都允许」");
        assert_eq!(grant_label.as_deref(), Some("本轮都允许这个工具"));
        assert!(can_remember, "MCP 工具要给「总是允许这个工具」");
        assert_eq!(kind, "mcp");

        // 规则真的落盘了，而且没把服务器那段写没
        let path = mcp::config::path(&state.db_path);
        assert_eq!(mcp::config::load_allow(&path), vec!["mcp__demo__echo"]);
        assert_eq!(mcp::config::load(&path).len(), 1, "mcpServers 要原样留着");

        // 下一轮：新的对象（新的一轮），同一条规则 —— 不问
        let next = FrontendConfirmer::new(&state, &tx);
        let ok = next.ask("mcp__demo__echo", &brief, &cancel).await;
        assert_eq!(ok.unwrap(), true, "跨轮的放行没带到下一轮");
        assert_eq!(
            seen.lock().map(|v| v.len()).unwrap_or_default(),
            1,
            "下一轮不该再弹框"
        );
    }

    /// 规则存不下来 → **这一次也不执行**（宁可多问一次，不可多放一次）。
    ///
    /// 反过来（先放行、写失败就当没点过）会让用户以为「以后都不问了」，
    /// 下次照问，而界面上一句话都不说。
    #[tokio::test]
    async fn a_rule_that_cannot_be_saved_denies_this_call() {
        let (_tmp, state) = app_state("mcp-unwritable");
        // 故意不建 `mcp.json`：`remember_allow` 在这种情况下是报错
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let cancel = CancellationToken::new();
        let brief = mcp_brief("mcp__demo__echo");

        let (r, ()) = tokio::join!(
            asker.ask("mcp__demo__echo", &brief, &cancel),
            answer_confirm_after(&seen, 0, &state, Verdict::AllowAlways)
        );
        let e = r.expect_err("规则没存下来就不能放行");
        assert!(matches!(e, super::super::policy::ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("没有执行"), "{}", e.message());
        assert!(!mcp::config::path(&state.db_path).exists(), "不该凭空建一个文件");
    }

    /// 没有 `persist` 的工具收到 `AllowAlways` → **按「允许这一次」处理，不记账**。
    ///
    /// 前端不画那个按钮，但后端不能假设前端永远不发送；更不许悄悄把本地写文件
    /// 记成一条跨轮规则——那就等于绕过了「每一次都由用户看着」。
    #[tokio::test]
    async fn allow_always_on_a_tool_without_persist_is_just_this_once() {
        let (_tmp, state) = app_state("mcp-no-persist");
        let (tx, seen) = events();
        let asker = FrontendConfirmer::new(&state, &tx);
        let cancel = CancellationToken::new();
        let brief = ask_brief();

        let (first, ()) = tokio::join!(
            asker.ask("kivai_write_file", &brief, &cancel),
            answer_confirm_after(&seen, 0, &state, Verdict::AllowAlways)
        );
        assert_eq!(first.unwrap(), true, "按「允许这一次」放行");

        let got = seen.lock().map(|v| v.clone()).unwrap_or_default();
        let StreamEvent::ToolConfirm { can_remember, .. } =
            got.first().expect("至少发了一条事件").clone()
        else {
            panic!("第一条事件必须是确认框：{got:?}");
        };
        assert!(!can_remember, "本地写文件不给「总是允许」");
        assert!(!mcp::config::path(&state.db_path).exists(), "什么都不该写");

        // 下一次照问（没有记成任何东西）
        let asker = FrontendConfirmer::with_wait(&state, &tx, Duration::from_millis(30));
        let e = asker
            .ask("kivai_write_file", &brief, &cancel)
            .await
            .expect_err("没记账就该再问");
        assert!(e.message().contains("没等到"), "{}", e.message());
    }
}
