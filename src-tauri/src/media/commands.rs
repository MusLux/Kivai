//! 图像 / 视频 / 语音识别 / 配音设置的命令。
//!
//! 和联网设置一样：每次回**完整状态**，前端不自己拼。`set_media_model` 的两个
//! 参数都为空 = 清掉这个用途。

use super::settings::{self, AsrProtocol, MediaRole, MediaState};
use crate::error::{KivaiError, Result};
use crate::state::AppState;
use tauri::{AppHandle, State};

#[tauri::command]
pub async fn get_media_state(state: State<'_, AppState>) -> Result<MediaState> {
    state.with_db(settings::snapshot)
}

/// 设置页「媒体保存位置」要显示的两条路径。
#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MediaRootState {
    /// 当前生效的位置（配置的位置不可用时已经落回内置默认）。
    pub path: String,
    /// 内置默认位置（「恢复默认」会回到这里）。
    pub default_path: String,
    /// 配置的位置这次没用了时的说明；正常是 `None`。
    pub note: Option<String>,
}

fn media_root_state(state: &AppState) -> Result<MediaRootState> {
    let path = state.media_root();
    let configured = state.with_db(|conn| settings::media_root(conn))?;
    // 配置了别的位置、但这次运行落回了默认：设置页要说明为什么，
    // 不然用户只看到一个跟自己设置不一样的路径。
    let note = configured
        .as_ref()
        .filter(|configured| !super::storage::same_path(configured, &path))
        .map(|configured| {
            format!(
                "设置的位置「{}」现在不可用，媒体正在保存到下面的默认位置。",
                configured.display()
            )
        });
    Ok(MediaRootState {
        path: path.display().to_string(),
        default_path: state.default_media_root().display().to_string(),
        note,
    })
}

#[tauri::command]
pub async fn get_media_root(state: State<'_, AppState>) -> Result<MediaRootState> {
    media_root_state(&state)
}

/// 保存媒体保存位置。`None` / 空串 = 恢复内置默认。
///
/// 只验证「能不能建、能不能写」，**不搬旧文件**：库里的绝对路径仍然指向老位置，
/// 老文件继续能看、能听、能删。新生成的文件从下一次开始走新位置。
#[tauri::command]
pub async fn set_media_root(
    app: AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
) -> Result<MediaRootState> {
    let (stored, resolved) = match path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        None => {
            let dir = state.default_media_root();
            std::fs::create_dir_all(&dir)
                .map_err(|e| KivaiError::Msg(format!("建不了默认媒体文件夹：{e}")))?;
            (None, dir)
        }
        Some(raw) => {
            let dir = super::storage::check_new_root(raw).map_err(KivaiError::Msg)?;
            (Some(dir.display().to_string()), dir)
        }
    };
    state.with_db(|conn| settings::set_media_root(conn, stored.as_deref()))?;
    state.set_media_root(resolved.clone());
    // 视频预览的 asset 协议 scope 跟着媒体根走；重启后由 setup 重新放行。
    crate::commands::allow_media_root(&app, &resolved);
    media_root_state(&state)
}

/// `verified` 只对语音识别/配音/文字识别有意义：模型名是否来自接入点的模型
/// 列表，缺省按已验证处理。图像/视频忽略它。
#[tauri::command]
pub async fn set_media_model(
    state: State<'_, AppState>,
    role: MediaRole,
    endpoint_id: Option<String>,
    model: Option<String>,
    verified: Option<bool>,
) -> Result<MediaState> {
    state.with_db(|conn| {
        settings::set(conn, role, endpoint_id.as_deref(), model.as_deref())?;
        if matches!(role, MediaRole::Audio | MediaRole::Speech | MediaRole::Ocr) {
            settings::set_verified(conn, role, verified.unwrap_or(true))?;
        }
        // 选云端配音模型 = 当前提供方切到云端；清掉云端模型时如果还停在
        // 「云端」偏好就一并清空，避免停在不可用的提供方上却没有提示。
        if matches!(role, MediaRole::Speech) {
            let picked_cloud = endpoint_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|v| !v.is_empty())
                && model
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|v| !v.is_empty());
            if picked_cloud {
                crate::speech::config::set_provider(conn, Some("cloud"))?;
            } else {
                let cfg = crate::speech::config::load(conn)?;
                if cfg.provider.as_deref() == Some("cloud") {
                    crate::speech::config::set_provider(conn, None)?;
                }
            }
        }
        settings::snapshot(conn)
    })
}

/// 语音转写用哪种协议。和模型配置分开存：清掉模型不会忘掉用户选的协议。
#[tauri::command]
pub async fn set_audio_asr_protocol(
    state: State<'_, AppState>,
    protocol: AsrProtocol,
) -> Result<MediaState> {
    state.with_db(|conn| {
        settings::set_audio_protocol(conn, protocol)?;
        settings::snapshot(conn)
    })
}

/// 配音用哪种协议。和模型/音色配置分开存，也不和语音识别的协议共用。
#[tauri::command]
pub async fn set_speech_protocol(
    state: State<'_, AppState>,
    protocol: AsrProtocol,
) -> Result<MediaState> {
    state.with_db(|conn| {
        settings::set_speech_protocol(conn, protocol)?;
        settings::snapshot(conn)
    })
}
