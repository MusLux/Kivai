//! 联网设置的两条命令。
//!
//! 和深度AI 那几个设置命令一样：每次回**完整状态**，不是只回被改的那一项。
//! 前端不该自己拼这份状态。

use super::provider::{self, Role};
use super::settings::{self, WebState};
use crate::error::Result;
use crate::state::AppState;
use tauri::State;

#[tauri::command]
pub async fn get_web_state(state: State<'_, AppState>) -> Result<WebState> {
    state.with_db(settings::snapshot)
}

/// `endpoint_id` / `model` 任一为空 = 清掉提炼器（联网照常可用）。
#[tauri::command]
pub async fn set_web_extract(
    state: State<'_, AppState>,
    endpoint_id: Option<String>,
    model: Option<String>,
) -> Result<WebState> {
    state.with_db(|conn| {
        settings::set(conn, endpoint_id.as_deref(), model.as_deref())?;
        settings::snapshot(conn)
    })
}

/// 换一个槽位的服务商。`role` 是 `"search"` / `"fetch"`。
///
/// 保存前会校验：服务商存在、支持这个能力、云端服务商已经配好 Key。
/// 不允许选一个“选上了但用不了”的状态。
#[tauri::command]
pub async fn set_web_source(
    state: State<'_, AppState>,
    role: String,
    provider_id: String,
) -> Result<WebState> {
    let role = Role::parse(&role)?;
    state.with_db(|conn| {
        provider::set_selected(conn, role, &provider_id)?;
        settings::snapshot(conn)
    })
}

/// 保存一个服务商的 Key / 地址。`endpoint_id` 和 `api_key` 二选一：
/// 前者表示引用同厂商的 AI 接入点 Key（DeepSeek 对话和搜索共用一个 Key）。
#[tauri::command]
pub async fn set_web_provider_config(
    state: State<'_, AppState>,
    provider_id: String,
    api_key: Option<String>,
    base_url: Option<String>,
    endpoint_id: Option<String>,
    custom: Option<String>,
) -> Result<WebState> {
    state.with_db(|conn| {
        provider::set_config(
            conn,
            &provider_id,
            api_key.as_deref(),
            base_url.as_deref(),
            endpoint_id.as_deref(),
            custom.as_deref(),
        )?;
        settings::snapshot(conn)
    })
}

/// 重置一个服务商的配置：删掉 Key / 地址，回到未配置。
///
/// 不会自动改搜索/抓取槽位；如果它正被使用，设置页会显示「不可用」，由用户
/// 自己另选一个来源。
#[tauri::command]
pub async fn reset_web_provider_config(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<WebState> {
    state.with_db(|conn| {
        provider::reset_config(conn, &provider_id)?;
        settings::snapshot(conn)
    })
}

/// 真发一次请求，验证 Key / 地址。**会消耗服务商额度**，界面上要写清楚。
#[tauri::command]
pub async fn test_web_provider(
    state: State<'_, AppState>,
    provider_id: String,
    role: String,
) -> Result<String> {
    let role = Role::parse(&role)?;
    // 先在 DB 锁里解析出实现；网络请求必须在锁外跑，否则一个慢请求会卡死
    // 所有数据库操作（见 `AppState::with_db` 的注释）。
    let target = state.with_db(|conn| provider::test_target(conn, &provider_id, role))?;
    provider::run_test(target).await
}
