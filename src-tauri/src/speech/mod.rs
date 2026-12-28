//! 配音：云端模型与本地配音插件统一成一个提供方目录。
//!
//! - `config`：当前提供方、当前音色、「其他」里的角色音色（v2 配置与旧版迁移）；
//! - `provider`：解析规则（当前/固定条目/显式角色/提供方/音色）与错误提示；
//! - `registry`：收集云端 + 本地提供方、缓存本地引擎、统一执行入口 [`registry::SpeechHub`]；
//! - `cloud`：包一层现有 `media::speech`；
//! - `engine` / `matcha` / `moss` / `audio`：本地引擎接口、Matcha 与 MOSS-TTS-Nano 实现和 WAV 封装；
//!   `moss_meta` / `moss_tokenizer` 是 MOSS 的元数据解析与纯 Rust SentencePiece 分词。
//!
//! 设置页通过下面 10 个命令读写；正式生成走 `kivai_generate_speech` 工具。

pub mod audio;
pub mod cloud;
pub mod config;
pub mod engine;
pub mod matcha;
pub mod moss;
pub mod moss_meta;
pub mod moss_tokenizer;
pub mod provider;
pub mod registry;
pub mod voice_store;

use crate::error::{KivaiError, Result};
use crate::state::AppState;
use config::CurrentVoice;
use provider::SpeechBackend;
use registry::{SpeechPreview, SpeechStateView};
pub use registry::SpeechManager;
use std::path::PathBuf;
use tauri::State;

fn session_ref(session_id: &Option<String>) -> Option<&str> {
    session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// 设置页「配音」卡片的完整状态：提供方列表、当前音色配置、解析结果和警告。
#[tauri::command]
pub async fn get_speech_state(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<SpeechStateView> {
    registry::build_state(&state, session_ref(&session_id))
}

/// 记住当前提供方（`Auto` 当前音色跟随它；选本地自带音色时设置页会自动切过去）。
/// 工具按 role/provider 显式选择时不受它限制。
#[tauri::command]
pub async fn speech_set_provider(
    state: State<'_, AppState>,
    session_id: Option<String>,
    provider: Option<String>,
) -> Result<SpeechStateView> {
    let provider = provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    state.with_db(|conn| config::set_provider(conn, provider.as_deref()))?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 保存当前音色（`Auto { voice }` 或固定到「其他」里的某条 `Saved { entryId }`）。
#[tauri::command]
pub async fn speech_set_current(
    state: State<'_, AppState>,
    session_id: Option<String>,
    current: CurrentVoice,
) -> Result<SpeechStateView> {
    state.with_db(|conn| config::set_current(conn, current))?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 在「其他」里新增或改一条角色音色。`id` 有值 = 改已有条目。
#[tauri::command]
pub async fn speech_save_voice(
    state: State<'_, AppState>,
    session_id: Option<String>,
    id: Option<String>,
    provider: String,
    label: String,
    voice: String,
) -> Result<SpeechStateView> {
    state.with_db(|conn| {
        config::save_voice(conn, id.as_deref(), &provider, &label, &voice).map(|_| ())
    })?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 从「其他」里移除一条；当前音色正固定到它时自动回到自动模式。
#[tauri::command]
pub async fn speech_remove_voice(
    state: State<'_, AppState>,
    session_id: Option<String>,
    id: String,
) -> Result<SpeechStateView> {
    state.with_db(|conn| config::remove_voice(conn, &id))?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 重新检查本地配音插件并释放已载入的引擎（装在插件后刷新用）。
#[tauri::command]
pub async fn speech_rescan(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<SpeechStateView> {
    state.speech.clear_engine();
    registry::build_state(&state, session_ref(&session_id))
}

/// 克隆音色命令的目标：必须是一个可用、且清单声明 `tts.voiceClone: true` 的本地插件。
fn clone_target(
    state: &AppState,
    session_id: Option<&str>,
    provider: &str,
) -> Result<(crate::deep::extension::manifest::TtsSpec, PathBuf)> {
    let provider = provider.trim();
    let (providers, _) = registry::collect_providers(state, session_id)?;
    let found = provider::find_provider(&providers, provider).ok_or_else(|| {
        KivaiError::Msg(format!("没有叫「{provider}」的配音提供方。"))
    })?;
    if !found.status.available {
        let reason = if found.status.reason.trim().is_empty() {
            "当前不可用".to_string()
        } else {
            found.status.reason.clone()
        };
        return Err(KivaiError::Msg(format!(
            "配音提供方「{}」当前不可用：{reason}",
            found.status.name
        )));
    }
    match &found.backend {
        SpeechBackend::Local { spec, root, .. } => {
            if !voice_store::clone_supported(spec) {
                return Err(KivaiError::Msg(format!(
                    "配音插件「{}」没有声明支持克隆音色（tts.voiceClone）。",
                    found.status.name
                )));
            }
            Ok((spec.clone(), root.clone()))
        }
        _ => Err(KivaiError::Msg("只有本地配音插件支持克隆音色。".into())),
    }
}

/// 给本地配音插件导入一个克隆音色（参考音频放进插件包 `voices/`，自动记入 `voices.json`）。
#[tauri::command]
pub async fn speech_clone_voice(
    state: State<'_, AppState>,
    session_id: Option<String>,
    provider: String,
    label: String,
    path: String,
) -> Result<SpeechStateView> {
    let (spec, root) = clone_target(&state, session_ref(&session_id), &provider)?;
    let source = PathBuf::from(path);
    tokio::task::spawn_blocking(move || voice_store::add(&root, &spec, &label, &source))
        .await
        .map_err(|e| KivaiError::Msg(format!("克隆音色失败：{e}")))?
        .map_err(KivaiError::Msg)?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 改一条克隆音色的显示名（内置音色不能改）。
#[tauri::command]
pub async fn speech_rename_cloned_voice(
    state: State<'_, AppState>,
    session_id: Option<String>,
    provider: String,
    voice: String,
    label: String,
) -> Result<SpeechStateView> {
    let (spec, root) = clone_target(&state, session_ref(&session_id), &provider)?;
    tokio::task::spawn_blocking(move || voice_store::rename(&root, &spec, &voice, &label))
        .await
        .map_err(|e| KivaiError::Msg(format!("克隆音色改名失败：{e}")))?
        .map_err(KivaiError::Msg)?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 删一条克隆音色（连参考音频一起删；内置音色不能删）。
#[tauri::command]
pub async fn speech_delete_cloned_voice(
    state: State<'_, AppState>,
    session_id: Option<String>,
    provider: String,
    voice: String,
) -> Result<SpeechStateView> {
    let (spec, root) = clone_target(&state, session_ref(&session_id), &provider)?;
    tokio::task::spawn_blocking(move || voice_store::remove(&root, &spec, &voice))
        .await
        .map_err(|e| KivaiError::Msg(format!("删除克隆音色失败：{e}")))?
        .map_err(KivaiError::Msg)?;
    registry::build_state(&state, session_ref(&session_id))
}

/// 「试听」：用和正式生成相同的当前音色解析合成固定试听句，不落盘。
#[tauri::command]
pub async fn preview_speech(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<SpeechPreview> {
    registry::preview_current(&state, session_ref(&session_id)).await
}
