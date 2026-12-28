//! Tauri 命令层：前端能调用的全部接口都在这里。
//!
//! 一条纪律：**数据库锁绝不跨 `.await` 持有**。所有查询都包在 `state.with_db(|conn| …)`
//! 这种同步闭包里，闭包内不出现 await。否则一次慢查询会把整个异步运行时卡住，
//! 界面上表现为「整个应用没反应」。

use crate::attachment;
use crate::cache_stats::CacheScan;
use crate::db;
use crate::domain::{
    CleanupDigest, CompactionBoundary, Endpoint, FinishReason, GenStats, Memory, MemoryDigest, Message, MessageSegment,
    ModelInfo, Protocol, ProviderCatalogEntry, ProviderModel, Session, SessionSummary, StreamEvent,
    ThinkingLevel, Tier, ToolSource, ToolTrace,
};
use crate::error::{FailureKind, KivaiError, Result, fail};
use crate::memory;
use crate::provider;
use crate::state::AppState;
use crate::subagent_reports;
use crate::tools::confirm::DenyAll;
use crate::tools::{ToolBox, ToolList};
use crate::turn;
use rusqlite::Connection;
use serde::Serialize;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;

// ─────────────────────────── 应用生命周期 ───────────────────────────

/// **唯一**的真退出入口：标题栏菜单和托盘菜单都走这里。
///
/// 单独一条命令，而不是让前端调 `window.close()`：那个现在只会藏窗口
/// （见 `lib.rs` 的 `on_window_event`）。放这里而不是 `lib.rs`，是因为
/// `#[tauri::command]` 在 crate 根上生成的宏会和 `generate_handler!` 的
/// 同名导入撞车。
#[tauri::command]
pub fn quit_app(app: AppHandle) {
    crate::QUITTING.store(true, Ordering::SeqCst);
    app.exit(0);
}

// ─────────────────────────── 图片回看 ───────────────────────────

fn data_url(mime: &str, bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// 一张已落库图片的缩略图（`data:` URL）。界面上历史消息的图带用它。
///
/// 缩略图在落库时就已经编码成 JPEG（见 `capture::encode_thumb`），所以这里
/// 按 `image/jpeg` 标；不按原图 mime 标——用原图 mime 标一份 JPEG 字节，
/// 浏览器会拒绝渲染。
#[tauri::command]
pub fn image_thumb(state: State<'_, AppState>, id: String) -> Result<String> {
    state.with_db(|conn| {
        let (_, bytes) = db::image_bytes(conn, &id, true)?
            .ok_or_else(|| KivaiError::Msg("这张图片已经不在了（会话可能被清空过）。".into()))?;
        Ok(data_url("image/jpeg", &bytes))
    })
}

/// 一张已落库图片的完整版（`data:` URL）。点开大图时用。
///
/// 优先返回界面查看用的原图；老图没有原图时回退到模型副本。发模型的那份
/// 不经过这里（见 `db::image_display_bytes` 的注释）。
#[tauri::command]
pub fn image_data(state: State<'_, AppState>, id: String) -> Result<String> {
    state.with_db(|conn| {
        let (mime, bytes) = db::image_display_bytes(conn, &id)?
            .ok_or_else(|| KivaiError::Msg("这张图片已经不在了（会话可能被清空过）。".into()))?;
        Ok(data_url(&mime, &bytes))
    })
}

// ─────────────────────────── 工具输出回看 ───────────────────────────

/// 给 agent 工具循环用的落库口：负责写原始结果文件、追加已定稿的 API 轮。
pub(crate) struct ToolTurnSink<'a> {
    state: &'a AppState,
    session_id: String,
    anchor_message_id: String,
}

impl<'a> ToolTurnSink<'a> {
    pub(crate) fn new(state: &'a AppState, session_id: &str, anchor_message_id: &str) -> Self {
        Self {
            state,
            session_id: session_id.to_string(),
            anchor_message_id: anchor_message_id.to_string(),
        }
    }
}

impl crate::agent::TurnSink for ToolTurnSink<'_> {
    fn open_turn(&self, row_id: &str) -> bool {
        let data_dir = self.state.data_dir();
        let opened = self.state.with_db(|conn| {
            let alive =
                db::ensure_tool_turn(conn, &self.session_id, &self.anchor_message_id, row_id)?;
            let stale_files = if alive {
                db::prune_incomplete_turns(conn, &self.session_id)?
            } else {
                Vec::new()
            };
            Ok((alive, stale_files))
        });
        match opened {
            Ok((alive, stale_files)) => {
                if !stale_files.is_empty() {
                    crate::tools::archive::remove_result_files(&data_dir, &stale_files);
                }
                alive
            }
            Err(e) => {
                eprintln!("[回放] 工具链表头没建成：{e}");
                false
            }
        }
    }

    fn save_round(&self, row_id: &str, rp: crate::agent::RoundPersist) -> bool {
        let data_dir = self.state.data_dir();
        let mut new_files = Vec::new();
        let mut written = Vec::new();
        for file in &rp.files {
            match crate::tools::archive::write_result_file(
                &data_dir,
                &self.session_id,
                &file.archive_id,
                &file.body,
            ) {
                Ok((rel_path, raw_bytes, original_bytes, truncated)) => {
                    written.push(rel_path.clone());
                    new_files.push(db::NewToolResultFile {
                        archive_id: file.archive_id.clone(),
                        rel_path,
                        raw_bytes,
                        original_bytes,
                        truncated,
                    });
                }
                Err(e) => eprintln!("[回放] 原始结果文件没写成：{e}"),
            }
        }
        let stored = self.state.with_db(|conn| {
            let saved = db::append_tool_round(
                conn,
                &self.session_id,
                row_id,
                &rp.round,
                &rp.dropped,
                &rp.overrides,
                &new_files,
            )?;
            let mut evicted = Vec::new();
            if saved {
                match db::enforce_tool_result_quota(conn) {
                    Ok(paths) => evicted = paths,
                    Err(e) => eprintln!("[回放] 工具结果配额清理失败：{e}"),
                }
            }
            Ok((saved, evicted))
        });
        match stored {
            Ok((true, evicted)) => {
                if !evicted.is_empty() {
                    crate::tools::archive::remove_result_files(&data_dir, &evicted);
                }
                true
            }
            Ok((false, evicted)) => {
                crate::tools::archive::remove_result_files(&data_dir, &written);
                if !evicted.is_empty() {
                    crate::tools::archive::remove_result_files(&data_dir, &evicted);
                }
                false
            }
            Err(e) => {
                eprintln!("[回放] 工具轮没落库：{e}");
                crate::tools::archive::remove_result_files(&data_dir, &written);
                false
            }
        }
    }
}

/// 轮内压缩摘要的落库口：校验水位线和游标通过后立刻 upsert
/// `session_summaries`。和 `ToolTurnSink` 一样只在命令层碰数据库。
pub(crate) struct SessionSummarySink<'a> {
    state: &'a AppState,
    session_id: String,
}

impl<'a> SessionSummarySink<'a> {
    pub(crate) fn new(state: &'a AppState, session_id: &str) -> Self {
        Self {
            state,
            session_id: session_id.to_string(),
        }
    }
}

impl crate::agent::SummarySink for SessionSummarySink<'_> {
    fn save_summary(
        &self,
        p: crate::agent::SummaryPersist,
    ) -> Option<CompactionBoundary> {
        let result = self.state.with_db(|conn| {
            let (upto_created_at, covered_count) =
                db::message_watermark(conn, &self.session_id, &p.upto_message_id)?
                    .ok_or_else(|| {
                        KivaiError::Msg("摘要水位线指向的消息不存在，未保存摘要。".into())
                    })?;
            let created_at = db::now_ms();
            let summary = SessionSummary {
                session_id: self.session_id.clone(),
                summary: p.summary.clone(),
                upto_message_id: p.upto_message_id.clone(),
                upto_created_at,
                covered_count,
                deep_on: memory::long_term_is_live(conn),
                created_at,
                imported_at: None,
                upto_tool_round_seq: p.upto_tool_round_seq,
            };
            let boundary = CompactionBoundary {
                id: db::new_id(),
                session_id: self.session_id.clone(),
                anchor_message_id: p.upto_message_id,
                anchor_tool_round_seq: p.upto_tool_round_seq,
                covered_count,
                summary: p.summary,
                source: p.source.to_string(),
                created_at,
            };
            db::upsert_session_summary(conn, &summary)?;
            // 摘要和可见边界同生共死：同一个事务里写入，不会出现「摘要换了但
            // 界面没有边界」或反过来的半截状态。
            db::insert_compaction(conn, &boundary)?;
            // 摘要换了，旧的上下文快照不再适用；和摘要写在同一事务里。
            db::reset_context_snapshot(conn, &self.session_id)?;
            Ok(boundary)
        });
        match result {
            Ok(boundary) => {
                // 自动压缩成功：连续失败计数清零。读文件正文还留在 ReadState 里，
                // 但去重先整个失效；需要立刻回摆的最近文件由调用方重标 visible。
                self.state.clear_compress_failures(&self.session_id);
                self.state.read_state(&self.session_id).mark_all_stale();
                Some(boundary)
            }
            Err(e) => {
                eprintln!("[compact] 轮内摘要没落库：{e}");
                None
            }
        }
    }

    fn compress_failures(&self) -> usize {
        self.state.compress_failures(&self.session_id)
    }

    fn note_compress_failure(&self) -> usize {
        self.state.note_compress_failure(&self.session_id)
    }
}

/// 数据库事务提交后删除工具结果文件/会话目录。
pub(crate) fn cleanup_tool_files(state: &AppState, cleanup: db::ToolFileCleanup) {
    let data_dir = state.data_dir();
    if !cleanup.files.is_empty() {
        crate::tools::archive::remove_result_files(&data_dir, &cleanup.files);
    }
    for session_id in cleanup.session_dirs {
        if let Err(e) = crate::tools::archive::remove_session_results(&data_dir, &session_id) {
            eprintln!("[归档] 工具结果目录没删干净：{e}");
        }
    }
}

/// 预检索/普通对话的工具输出只给界面展开看，写到会话的工具结果目录并登记。
pub(crate) fn save_ui_tool_outputs(
    state: &AppState,
    session_id: &str,
    outputs: &[crate::domain::ToolOutputRecord],
) {
    if outputs.is_empty() {
        return;
    }
    let data_dir = state.data_dir();
    for item in outputs {
        if item.call_id.trim().is_empty() {
            continue;
        }
        match crate::tools::archive::write_result_file(
            &data_dir,
            session_id,
            &item.call_id,
            &item.output,
        ) {
            Ok((rel_path, raw_bytes, original_bytes, file_truncated)) => {
                let truncated = file_truncated || item.truncated;
                let stored = state.with_db(|conn| {
                    db::insert_ui_tool_result_file(
                        conn,
                        session_id,
                        &db::NewToolResultFile {
                            archive_id: item.call_id.clone(),
                            rel_path: rel_path.clone(),
                            raw_bytes,
                            original_bytes,
                            truncated,
                        },
                    )
                });
                if let Err(e) = stored {
                    eprintln!("[工具输出] 界面完整输出没落库：{e}");
                    crate::tools::archive::remove_result_files(&data_dir, &[rel_path]);
                }
            }
            Err(e) => eprintln!("[工具输出] 界面完整输出没写文件：{e}"),
        }
    }
    // 界面专用输出和回放原始结果共用配额；写完一批后统一收一次。
    let evicted = state
        .with_db(db::enforce_tool_result_quota)
        .unwrap_or_else(|e| {
            eprintln!("[工具输出] 配额清理失败：{e}");
            Vec::new()
        });
    if !evicted.is_empty() {
        crate::tools::archive::remove_result_files(&data_dir, &evicted);
    }
}

/// 界面展开工具单步时要看的完整输出。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutputView {
    pub output: String,
    pub truncated: bool,
    /// 原始结果文件已经按容量或保留期清理（或磁盘文件不在了）。
    pub evicted: bool,
}

fn tool_output_from_file_row(
    data_dir: &std::path::Path,
    row: &db::ToolResultFileRow,
) -> Result<ToolOutputView> {
    if row.evicted_at.is_some() {
        return Ok(ToolOutputView {
            output: String::new(),
            truncated: false,
            evicted: true,
        });
    }
    let Some((text, cut)) = crate::tools::archive::read_result_file_prefix(
        data_dir,
        &row.rel_path,
        crate::tools::archive::UI_OUTPUT_MAX_BYTES,
    )?
    else {
        return Ok(ToolOutputView {
            output: String::new(),
            truncated: false,
            evicted: true,
        });
    };
    Ok(ToolOutputView {
        output: text,
        truncated: row.truncated || cut,
        evicted: false,
    })
}

fn call_matches_ui_id(call: &crate::tool_replay::ReplayCall, call_id: &str) -> bool {
    call.ui_id == call_id || call.id == call_id || call.archive_id == call_id
}

fn tool_output_from_call(
    conn: &rusqlite::Connection,
    data_dir: &std::path::Path,
    session_id: &str,
    call: &crate::tool_replay::ReplayCall,
) -> Result<Option<ToolOutputView>> {
    let archive_id = call.archive_id.trim();
    if !archive_id.is_empty()
        && let Some(row) = db::get_tool_result_file(conn, session_id, archive_id)?
    {
        return Ok(Some(tool_output_from_file_row(data_dir, &row)?));
    }
    let inline = call
        .wire
        .as_ref()
        .map(|wire| wire.content.as_str())
        .unwrap_or(call.result.as_str());
    if inline.is_empty() && call.result.is_empty() {
        return Ok(None);
    }
    let truncated = call.result_chars > inline.chars().count();
    Ok(Some(ToolOutputView {
        output: inline.to_string(),
        truncated,
        evicted: false,
    }))
}

/// 取一条助手消息里某次工具调用的完整输出（只给界面看）。
///
/// 先按消息前面的锚点找到工具链，再从轮次里按界面调用 id 定位调用；有原始文件
/// 就读前 256 KB，没有就回退轮次里的 wire 文本。预检索/普通对话的输出按调用 id
/// 单独存成界面专用文件。
#[tauri::command]
pub fn get_tool_output(
    state: State<'_, AppState>,
    message_id: String,
    call_id: String,
) -> Result<Option<ToolOutputView>> {
    let data_dir = state.data_dir();
    state.with_db(|conn| {
        resolve_tool_output(conn, &data_dir, &message_id, &call_id)
    })
}

fn resolve_tool_output(
    conn: &rusqlite::Connection,
    data_dir: &std::path::Path,
    message_id: &str,
    call_id: &str,
) -> Result<Option<ToolOutputView>> {
    let Some((session_id, anchor)) = db::message_anchor_for_tool_output(conn, message_id)?
    else {
        return Ok(None);
    };
    let present: std::collections::HashSet<String> = [anchor.clone()].into_iter().collect();
    let turns =
        db::tool_turns_for_session_replay(conn, &session_id, &present, None)?;
    let mut found: Option<crate::tool_replay::ReplayCall> = None;
    for turn in turns.iter().rev() {
        if turn.anchor_message_id != anchor {
            continue;
        }
        let (rounds, dropped) =
            crate::tool_replay::visible_rounds_with_dropped(&turn.payload, true);
        for call in dropped.iter().rev() {
            if call_matches_ui_id(call, call_id) {
                found = Some(call.clone());
                break;
            }
        }
        if found.is_some() {
            break;
        }
        'rounds: for round in rounds.iter().rev() {
            for call in round.calls.iter().rev() {
                if call_matches_ui_id(call, call_id) {
                    found = Some(call.clone());
                    break 'rounds;
                }
            }
        }
        if found.is_some() {
            break;
        }
    }
    if let Some(call) = found {
        return tool_output_from_call(conn, data_dir, &session_id, &call);
    }
    if let Some(row) = db::get_tool_result_file(conn, &session_id, call_id)?
        && row.tool_turn_id.is_empty()
    {
        return Ok(Some(tool_output_from_file_row(data_dir, &row)?));
    }
    Ok(None)
}

/// 用户从文件选择器/拖拽给的一个文件 → 输入框里的附件。
///
/// **不查工作目录**：路径是用户自己挑的，这一下就是授权（理由见 `attachment` 模块
/// 顶上）。图片按 `capture` 的规则缩放/编码，PDF/PPTX/DOCX 抽成文字，其它按
/// 常见编码的文本读（UTF-8/GBK/Big5/Shift_JIS 自动识别）。异步：抽取可能在
/// 60 秒这一量级，不能堵住命令线程。
#[tauri::command]
pub async fn attach_path(
    state: State<'_, AppState>,
    path: String,
) -> Result<attachment::AttachmentDto> {
    // 文本/文档附件的唯一判据就是深度AI 开关（用户 2026-12-10 定的）：关着时
    // 添加即拒绝，不抽取、不落库，也不留一个之后读不到的引用。图片不受影响。
    let allow_text = state.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
    // 识别引擎是惰性构造的：这里只查插件文件，模型在解析线程里第一次
    // 用到时才载入。没有可用的识别提供方时是 `None`，扫描页回到原来的「没有文字」。
    let ocr = crate::ocr::active_service(state.inner())?;
    let audio_dir = state.attachment_audio_dir();
    attachment::from_path_async(path, allow_text, ocr, &audio_dir)
        .await
        .map_err(|e| KivaiError::Msg(e.message().to_string()))
}

/// 粘贴进来的文件字节（没有路径，前端给 base64）。图片、文档和文本都走这一条。
#[tauri::command]
pub async fn attach_bytes(
    state: State<'_, AppState>,
    name: String,
    data: String,
) -> Result<attachment::AttachmentDto> {
    let allow_text = state.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
    let ocr = crate::ocr::active_service(state.inner())?;
    let audio_dir = state.attachment_audio_dir();
    attachment::from_base64_async(&name, &data, allow_text, ocr, &audio_dir)
        .await
        .map_err(|e| KivaiError::Msg(e.message().to_string()))
}

// ─────────────────────────── 模型服务商 ───────────────────────────

#[tauri::command]
pub async fn list_endpoints(state: State<'_, AppState>) -> Result<Vec<Endpoint>> {
    state.with_db(db::list_endpoints)
}

/// 随包内置的第三方服务商目录（目前只有 DeepSeek）。新增时列服务商、
/// 「获取可用模型」和编辑时「恢复默认模型」都用它。数据编译在二进制里，
/// 不读用户数据库。
#[tauri::command]
pub async fn list_provider_catalog() -> Result<Vec<ProviderCatalogEntry>> {
    crate::provider_catalog::list()
}

/// 重新读 `models.yml` 并同步进库。打开「模型」设置时调用，
/// 用户手改文件后不用重启就能生效。
#[tauri::command]
pub async fn reload_model_config(state: State<'_, AppState>) -> Result<Vec<Endpoint>> {
    let db_path = state.db_path.clone();
    let eps = state.with_db(|conn| crate::model_config::reload(conn, &db_path))?;
    state.clear_tool_activation();
    Ok(eps)
}

/// 保存一个模型服务商。
///
/// `draft.api_key` 的三态：
/// - `None` —— 不改密钥（编辑时用户没重填；但如果 API 地址变了，后端会
///   主动清空旧 Key，不让旧 Key 跟着新地址继续用）
/// - `Some("")` —— 编辑时清空；新建时当作没填（新建表单里没有可清的旧 Key，
///   但可能碰上「手删 models.yml 后留下的隐藏行」，留空应当保留它的 Key）
/// - `Some(k)` —— 设为 k（加密后入库）
///
/// 写文件在前、写库在后；文件是唯一事实来源，写文件失败时库不会被改。
#[tauri::command]
pub async fn save_provider(
    state: State<'_, AppState>,
    draft: crate::model_config::ProviderDraft,
) -> Result<Endpoint> {
    // 加密放在锁外面做。DPAPI 很快，但没必要占着锁。
    let key_enc = match draft.api_key.as_deref() {
        None => None,
        // 编辑时传空串 = 清空。存**空 blob**，不拿空串去加密一遍（理由同旧实现：
        // 密文非空会被当成「已存 Key」）。新建表单里的空串只是没填：不清任何
        // 东西，还能保住手删 YAML 后隐藏行里留着的那把 Key。
        Some(k) if k.trim().is_empty() => draft.editing.then(Vec::new),
        Some(k) => Some(crate::dpapi::protect(k.trim())?),
    };

    let db_path = state.db_path.clone();
    let saved = state.with_db(|conn| {
        crate::model_config::save_provider(conn, &db_path, &draft, key_enc)
    })?;
    // 服务商/模型目录变了，自动档的工具组阈值要重算。
    state.clear_tool_activation();
    Ok(saved)
}

/// 删除一个服务商：`models.yml` 里去掉，数据库里的 Key 一起删。
#[tauri::command]
pub async fn delete_provider(state: State<'_, AppState>, id: String) -> Result<()> {
    let db_path = state.db_path.clone();
    state.with_db(|conn| crate::model_config::delete_provider(conn, &db_path, &id))?;
    state.clear_tool_activation();
    Ok(())
}

/// 用表单里的地址、协议和 Key 去服务商那边列一次可用模型。
///
/// 只服务于「自定义模型 API」表单：第三方服务商的清单直接读随包目录
/// （`list_provider_catalog`），不联网、也不需要 Key。
///
/// Key 的选择顺序：
/// - 表单里填了新 Key，就用新的，完全不碰库里的密钥；
/// - 没填、但带了 `endpoint_id`，且地址和保存时一致，才解密这个接入点
///   已存的 Key。地址改过时拒绝，避免把旧 Key 发到新地址；
/// - 都没有就不带 Key 请求。
///
/// 解密只发生在用户点击「获取可用模型」时，不在后台自动使用。
#[tauri::command]
pub async fn fetch_provider_models(
    state: State<'_, AppState>,
    base_url: String,
    protocol: Protocol,
    api_key: Option<String>,
    endpoint_id: Option<String>,
) -> Result<Vec<ProviderModel>> {
    let base_url = provider::normalize_base(&base_url);
    if base_url.is_empty() {
        return fail("模型服务地址不能为空。");
    }

    let typed_key = api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let key = match typed_key {
        Some(key) => Some(key.to_string()),
        None => match endpoint_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            None => None,
            Some(id) => {
                let row = state
                    .with_db(|conn| db::get_endpoint(conn, id))?
                    .ok_or_else(|| {
                        KivaiError::Msg("找不到这个服务商，请先保存后再获取模型。".into())
                    })?;
                if row.kind != crate::domain::EndpointKind::Custom {
                    return fail("第三方服务商不联网获取模型，请使用随包的服务商目录。");
                }
                if provider::normalize_base(&row.base_url) != base_url {
                    return fail("API 地址改过了，请先填写新的 API Key 再获取模型。");
                }
                if row.api_key_enc.is_empty() {
                    None
                } else {
                    Some(crate::dpapi::unprotect(&row.api_key_enc).map_err(|e| {
                        KivaiError::Msg(format!("读取已保存的 API Key 失败：{e}"))
                    })?)
                }
            }
        },
    };
    let list = provider::list_models(&state.http, protocol, &base_url, key.as_deref()).await?;

    // OpenAI 规范只保证 `/v1/models` 返回 ID；显示名原样用 ID。窗口/最大输出
    // 只有少数兼容服务商（OpenRouter 等）会额外报，`list_models` 已经顺手读进
    // `ModelInfo`；没报的仍然是 0（= 没填，运行时按 64K 兜底），让用户自己补。
    // 报超上限的值夹回可保存范围，否则用户一保存就会撞 `models.yml` 的校验。
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in list {
        if !seen.insert(m.id.clone()) {
            continue;
        }
        out.push(ProviderModel {
            id: m.id.clone(),
            name: m.id,
            context_window: m
                .context_window
                .unwrap_or(0)
                .min(crate::context_budget::MAX_CONTEXT_LENGTH),
            max_tokens: m
                .max_tokens
                .unwrap_or(0)
                .min(crate::model_config::MAX_MAX_TOKENS),
            // 从 /v1/models 探测出来的条目没有视频适配器声明；
            // 保存时 `resolve_draft` 会按 id 把已有的声明带回来。
            video_api: None,
        });
        if out.len() >= 500 {
            break;
        }
    }
    Ok(out)
}

/// 用系统默认程序打开 `models.yml`。只在新增/编辑服务商的界面上出现。
#[tauri::command]
pub async fn open_model_config(state: State<'_, AppState>) -> Result<()> {
    let path = crate::model_config::config_path(&state.db_path);
    if !path.exists() {
        return fail(format!(
            "模型配置文件不见了：{}。重启一次让程序重新生成，再从回收站恢复手改的内容。",
            path.display()
        ));
    }
    tokio::task::spawn_blocking(move || crate::deep::tools::opener::shell_open(&path))
        .await
        .map_err(|e| KivaiError::Msg(format!("打开模型配置文件失败：{e}")))?
        .map_err(KivaiError::Msg)
}

/// 拉某个已保存接入点的模型列表。媒体/语音选择器仍然实时拉；
/// 聊天选择器改读 `Endpoint.models`（`models.yml` 同步来的目录）。
#[tauri::command]
pub async fn list_models(state: State<'_, AppState>, endpoint_id: String) -> Result<Vec<ModelInfo>> {
    // 先把要用的东西取出来，锁随即释放——HTTP 请求不持锁
    let (protocol, base_url, api_key) =
        state.with_db(|conn| turn::endpoint_creds(conn, &endpoint_id))?;

    provider::list_models(&state.http, protocol, &base_url, turn::opt_key(&api_key)).await
}

// ─────────────────────────── 会话 ───────────────────────────

/// 归档项目里的会话是**只读记录**（用户 2026-10-22 定的）：能看历史，不能改名、
/// 清空、删会话、换模型。恢复项目之后才放开。
///
/// 放在基础命令这一层而不是只在界面上藏按钮：界面藏起来只是看不见，命令还在。
/// 判据只有 `db::session_is_archived` 这一条 SQL，不在这里重写一遍。
fn ensure_session_writable(conn: &rusqlite::Connection, id: &str) -> Result<()> {
    if db::session_is_archived(conn, id)? {
        return fail("归档项目里的会话是只读的。要修改，先从「归档」里恢复那个项目。");
    }
    Ok(())
}

#[tauri::command]
pub async fn create_session(state: State<'_, AppState>, op_id: String) -> Result<Session> {
    // 基础这条路只建未分组会话。项目下的会话走 `deep::commands::create_project_session`
    // ——基础层不认识项目，项目属于深度AI。
    //
    // `op_id` 是**一次用户意图**的键（见 `ops` 模块）：同一次点击被投递两次时
    // 返回同一个会话；用户再点一次新建 = 新意图 = 新 op_id = 新会话。
    let op_id = crate::ops::require_op_id(&op_id)?;
    match state.with_db(|conn| {
        crate::ops::begin(conn, &op_id, "create_session", "ungrouped")
    })? {
        crate::ops::Begin::New => {}
        crate::ops::Begin::Done(id) => {
            return match state.with_db(|conn| db::get_session(conn, &id))? {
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

    let result = state.with_db(|conn| db::create_session(conn, None, None, None));
    match result {
        Ok(s) => {
            // 会话已经建好了，记账失败不能把这个结果吞掉。
            if let Err(e) = state.with_db(|conn| crate::ops::finish_done(conn, &op_id, &s.id)) {
                eprintln!("[幂等] 新建会话已成功但记录没落库：{e}");
            }
            Ok(s)
        }
        Err(e) => {
            // 建库失败 = 确定没有产生会话，允许同一个 op_id 重试。
            let _ = state.with_db(|conn| crate::ops::finish_failed(conn, &op_id));
            Err(e)
        }
    }
}

#[tauri::command]
pub async fn list_sessions(state: State<'_, AppState>) -> Result<Vec<Session>> {
    state.with_db(db::list_sessions)
}

/// 启动时收掉上次没来得及收的空会话（判据见 `db::discard_blank_sessions`）。
/// 单独开一条命令而不是塞进 `list_sessions`：读接口不该顺手删数据。
#[tauri::command]
pub async fn discard_blank_sessions(state: State<'_, AppState>) -> Result<Vec<String>> {
    let (ids, cleanup) =
        state.with_db(db::discard_blank_sessions_with_cleanup)?;
    cleanup_tool_files(&state, cleanup);
    Ok(ids)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDetail {
    pub session: Session,
    pub messages: Vec<Message>,
    /// 这条会话所在的**项目**已经归档。界面据此切只读：能看历史，不能发消息。
    ///
    /// 未分组会话、或者项目还在建，都是 false。这里只报状态，不复制项目名字——
    /// 名字在项目列表里，归档面板自己拿得到。
    pub archived: bool,
    /// 当前的会话压缩摘要（没有就是 `None`）。界面据此决定 `/uncompress`
    /// 有没有东西可取消，以及上下文用量里摘要占多少。
    pub summary: Option<SessionSummary>,
    /// 会话时间线上的压缩边界（每次成功压缩一条，按时间升序）。界面在锚点
    /// 消息下面画分隔线、展开查看当时那份摘要。
    pub compactions: Vec<CompactionBoundary>,
}

#[tauri::command]
pub async fn load_session(state: State<'_, AppState>, id: String) -> Result<SessionDetail> {
    state.with_db(|conn| {
        let session =
            db::get_session(conn, &id)?.ok_or_else(|| KivaiError::Msg("这个会话不见了。".into()))?;
        let messages = db::list_messages(conn, &id)?;
        let archived = db::session_is_archived(conn, &id)?;
        let summary = db::get_session_summary(conn, &id)?;
        let compactions = db::list_session_compactions(conn, &id)?;
        Ok(SessionDetail {
            session,
            messages,
            archived,
            summary,
            compactions,
        })
    })
}

#[tauri::command]
pub async fn delete_session(state: State<'_, AppState>, id: String) -> Result<()> {
    // 目录要先读：会话行删了就查不到项目路径了。读不到（未分组/项目行丢了）
    // 不阻塞删除，报告清理按“没有”处理。
    let root = state.with_db(|conn| {
        ensure_session_writable(conn, &id)?;
        Ok(db::session_root_dir(conn, &id).ok().flatten())
    })?;
    // 会话马上就不在了：正在跑的生成/压缩、自动续聊、后台子 Agent 全停。
    //
    // 生成这一轮尤其不能留：它再往库里写会失败；要是正卡在确认框上，还会白等
    // 满五分钟，期间一直占着工作目录的组锁和全局名额，同目录别的会话全被堵住。
    state.abort_generation(&id);
    state.cancel_subagent_continue(&id);
    state.cancel_background_runs(&id);
    // 这个会话派出去的外部任务：已经结束的记录随会话一起删（产物文件在对端
    // 应用那边，不动）；还没结束的先取消，让对端迟到的交卷得到「任务已经结束」，
    // 会话马上不在了，结果没有地方放，不取消的话对端还在做，做完也白做。
    state.relay.purge_session_finished(&id);
    state.relay.cancel_session(&id, "所属会话已删除");
    // 默认目录里的媒体文件要跟着会话删；用户指定目录里的原件是产出，不在这里。
    // 路径必须在删行之前收集：消息级联删完就查不到了。
    let mut media_paths = state
        .with_db(|conn| db::media_cleanup_paths(conn, &id))
        .unwrap_or_default();
    // 音频附件文件也在默认目录里，跟着会话删。
    if let Ok(audio_paths) = state.with_db(|conn| db::audio_cleanup_paths(conn, &id)) {
        media_paths.extend(audio_paths);
    }
    let cleanup = state.with_db(|conn| db::delete_session_with_cleanup(conn, &id))?;
    crate::media::storage::remove_files(&media_paths);
    cleanup_tool_files(&state, cleanup);
    state.forget_tool_activation(&id);
    state.forget_read_state(&id);
    state.clear_compress_failures(&id);
    if let Some(root) = root {
        subagent_reports::remove_session_reports(std::path::Path::new(&root), &id);
    }
    Ok(())
}

#[tauri::command]
pub async fn rename_session(state: State<'_, AppState>, id: String, title: String) -> Result<()> {
    let title = title.trim().to_string();
    if title.is_empty() {
        return fail("标题不能是空的。");
    }
    state.with_db(|conn| {
        ensure_session_writable(conn, &id)?;
        db::rename_session(conn, &id, &title)
    })
}

/// 置顶 / 取消置顶。只改排序；归档项目的会话仍走只读检查。
#[tauri::command]
pub async fn set_session_pinned(
    state: State<'_, AppState>,
    id: String,
    pinned: bool,
) -> Result<()> {
    state.with_db(|conn| {
        ensure_session_writable(conn, &id)?;
        db::set_session_pinned(conn, &id, pinned)
    })
}

#[tauri::command]
pub async fn clear_session_messages(state: State<'_, AppState>, id: String) -> Result<()> {
    let root = state.with_db(|conn| {
        ensure_session_writable(conn, &id)?;
        Ok(db::session_root_dir(conn, &id).ok().flatten())
    })?;
    // 清空后旧结果没有上下文了：正在跑的生成/压缩、自动续聊、后台子 Agent
    // 一并停掉。不然它们清完还会接着往里写，看起来就像「清空没生效」。
    state.abort_generation(&id);
    state.cancel_subagent_continue(&id);
    state.cancel_background_runs(&id);
    // 默认目录里的媒体文件跟着这次清空一起删；用户指定目录里的原件留着。
    let mut media_paths = state
        .with_db(|conn| db::media_cleanup_paths(conn, &id))
        .unwrap_or_default();
    if let Ok(audio_paths) = state.with_db(|conn| db::audio_cleanup_paths(conn, &id)) {
        media_paths.extend(audio_paths);
    }
    let cleanup = state.with_db(|conn| db::clear_messages_with_cleanup(conn, &id))?;
    crate::media::storage::remove_files(&media_paths);
    cleanup_tool_files(&state, cleanup);
    // 对话清空了，之前加载过的组和读过的文件记录也跟着清掉。
    state.forget_tool_activation(&id);
    state.forget_read_state(&id);
    if let Some(root) = root {
        subagent_reports::remove_session_reports(std::path::Path::new(&root), &id);
    }
    Ok(())
}

/// 把较早的消息压成摘要（基础功能，深度AI 开关不影响能不能用）。
///
/// 只读/归档会话在这里挡掉；具体怎么压、压到哪一条，见 `crate::compact`。
#[tauri::command]
pub async fn compress_session(
    state: State<'_, AppState>,
    session_id: String,
    op_id: String,
    // `/compress 后面那句话`：给这次压缩的额外要求（比如重点保留什么）。
    // 不落库；没写就是 `None`。
    instructions: Option<String>,
) -> Result<SessionSummary> {
    // 同一次「压缩」意图被投递两次时只压一次；用户再点一次是新意图。
    // 结果引用存的是会话 id——摘要本身可以读库，不往记录里塞长文本。
    let op_id = crate::ops::require_op_id(&op_id)?;
    let fingerprint = format!("session:{session_id}");
    match state.with_db(|conn| {
        crate::ops::begin(conn, &op_id, "compress_session", &fingerprint)
    })? {
        crate::ops::Begin::New => {}
        crate::ops::Begin::Done(id) => {
            return match state.with_db(|conn| db::get_session_summary(conn, &id))? {
                Some(s) => Ok(s),
                None => fail("上次压缩的摘要已经不在了（可能被取消或又被压缩过）。"),
            };
        }
        crate::ops::Begin::Running => {
            return fail("这个会话正在压缩，等它跑完。");
        }
        crate::ops::Begin::Unknown => {
            return fail("上一次压缩的结果不确定，先看看会话里有没有摘要，再决定要不要重压。");
        }
        crate::ops::Begin::Conflict => {
            return fail("这次请求和之前那次不是同一个操作（操作 id 对不上）。");
        }
    }

    // 只读/归档校验失败、模型失败、用户取消都发生在摘要落库之前，确定没有
    // 副作用，所以走 `failed`（同一个 op_id 可以重试），不按「未知」处理。
    if let Err(e) = state.with_db(|conn| ensure_session_writable(conn, &session_id)) {
        let _ = state.with_db(|conn| crate::ops::finish_failed(conn, &op_id));
        return Err(e);
    }
    // 压缩也是这条会话的一轮：同一会话正在生成时拒绝（不打断它），跨会话可以
    // 并行。分组和名额与发消息完全同一套，所以同一工作目录里压缩和生成不会撞车。
    let group_key = state.with_db(|conn| {
        Ok(crate::deep::gate::group_key(&crate::deep::gate::check(
            conn,
            Some(&session_id),
        )?))
    })?;
    let turn_guard = match state.begin_generation(&session_id, &group_key) {
        Ok(g) => {
            // 这条会话可能正有一条自动续聊在跑：它不在用户轮次表里，但同样会
            // 往历史里写。用户主动点的压缩优先，把它停掉。
            state.cancel_subagent_continue(&session_id);
            g
        }
        Err(e) => {
            let _ = state.with_db(|conn| crate::ops::finish_failed(conn, &op_id));
            return Err(e);
        }
    };
    let cancel = turn_guard.cancel.clone();
    let _slot = match state.try_turn_slot(&turn_guard.group_key) {
        Some(slot) => slot,
        None => match state.acquire_turn_slot(&turn_guard.group_key, &cancel).await {
            Ok(slot) => slot,
            Err(e) => {
                let _ = state.with_db(|conn| crate::ops::finish_failed(conn, &op_id));
                return Err(e);
            }
        },
    };
    let result =
        crate::compact::compress(&state, &session_id, instructions.as_deref(), &cancel).await;
    match result {
        Ok(s) => {
            if let Err(e) = state.with_db(|conn| {
                crate::ops::finish_done(conn, &op_id, &session_id)
            }) {
                eprintln!("[幂等] 压缩已成功但记录没落库：{e}");
            }
            Ok(s)
        }
        Err(e) => {
            let _ = state.with_db(|conn| crate::ops::finish_failed(conn, &op_id));
            Err(e)
        }
    }
}

/// 取消压缩：删掉摘要，之后回放重新带上完整历史（原文一直在库里）。
#[tauri::command]
pub async fn clear_session_summary(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<()> {
    state.with_db(|conn| {
        ensure_session_writable(conn, &session_id)?;
        db::delete_session_summary(conn, &session_id)?;
        // 取消压缩 = 恢复完整历史，之前画的压缩边界也一起消失。
        db::delete_session_compactions(conn, &session_id)
    })?;
    // 用户手动取消了摘要：下次发送重新给自动压缩机会，不带着之前的失败计数。
    state.clear_compress_failures(&session_id);
    Ok(())
}

#[tauri::command]
pub async fn set_session_model(
    state: State<'_, AppState>,
    session_id: String,
    endpoint_id: String,
    model: String,
) -> Result<()> {
    state.with_db(|conn| {
        ensure_session_writable(conn, &session_id)?;
        db::set_session_model(conn, &session_id, &endpoint_id, &model)
    })?;
    // 换模型/接入点等于换了压缩的窗口和限制：之前那几次失败不再作数。
    state.clear_compress_failures(&session_id);
    Ok(())
}

/// 改这条会话的思考档位。走和发消息同一道归档只读检查；不写 `updated_at`。
#[tauri::command]
pub async fn set_session_thinking(
    state: State<'_, AppState>,
    session_id: String,
    level: ThinkingLevel,
) -> Result<()> {
    state.with_db(|conn| {
        ensure_session_writable(conn, &session_id)?;
        db::set_session_thinking(conn, &session_id, level)
    })
}

// ─────────────────────────── 对话 ───────────────────────────

/// 发一条消息并流式接收回复。前端通过 `on_event` 这个 Channel 拿增量。
///
/// 思考档位不从前端传：`turn::prepare` 会读这条会话的 `thinking_level`，
/// 所有对话路径（主对话、后台续聊、计划选择）因此天然一致。

/// 前端 invoke 本身失败（后端没来得及落任何助手消息）时补一条失败占位。
///
/// 正常情况下失败/停止由发送命令自己写进助手消息的 `turn_meta`；只有连命令都
/// 没跑起来时前端才走这里，免得重开后这一轮的错误无处可看。
#[tauri::command]
pub async fn record_turn_failure(
    state: State<'_, AppState>,
    session_id: String,
    endpoint_id: Option<String>,
    model: String,
    error: String,
) -> Result<()> {
    let error = error.trim().to_string();
    let error = if error.is_empty() {
        "这一轮出错了。".to_string()
    } else {
        error
    };
    state.with_db(|conn| {
        ensure_session_writable(conn, &session_id)?;
        if db::get_session(conn, &session_id)?.is_none() {
            return fail("会话已经不在了。");
        }
        Ok(())
    })?;
    let meta = crate::domain::TurnMeta::failed(Some(error), None);
    crate::turn::save_assistant(
        &state,
        &session_id,
        endpoint_id.as_deref(),
        &model,
        "",
        None,
        None,
        None,
        None,
        &[],
        Some(&meta),
    )?;
    state.with_db(|conn| db::touch_session(conn, &session_id))?;
    Ok(())
}

#[tauri::command]
pub async fn send_message(
    state: State<'_, AppState>,
    app: AppHandle,
    session_id: String,
    endpoint_id: String,
    model: String,
    content: String,
    // 这一句像是在要求动用户电脑上的东西（前端 `needsComputer` 判的，一个中文文本的
    // 启发式）。**它不拦任何东西**：深度AI 关着的时候这一轮照样正常发给模型，只是回复
    // 末尾会添一句指路的话（见 `turn::text_for_save`）。判错了也只是多一句话、或者
    // 少一句话的事。
    needs_computer: bool,
    // 联网开不开。`Some(false)` 才关；缺省按开（老前端不发这个字段）。
    // 和深度那条路是同一个默认值：两条路的开关不能各说各的。
    web_enabled: Option<bool>,
    // 用户随这条消息加的附件。老前端不发这个字段，按「没有」处理。
    attachments: Option<Vec<attachment::AttachmentArg>>,
    on_event: Channel<StreamEvent>,
) -> Result<()> {
    send_basic(
        &state,
        &app,
        session_id,
        endpoint_id,
        model,
        content,
        needs_computer,
        web_enabled,
        attachments,
        on_event,
    )
    .await
}

/// 基础对话的主体：落用户消息、准备上下文、跑工具循环或普通请求、收尾。
#[allow(clippy::too_many_arguments)]
async fn send_basic(
    state: &AppState,
    app: &AppHandle,
    session_id: String,
    endpoint_id: String,
    model: String,
    content: String,
    needs_computer: bool,
    web_enabled: Option<bool>,
    attachments: Option<Vec<attachment::AttachmentArg>>,
    on_event: Channel<StreamEvent>,
) -> Result<()> {
    let content = content.trim().to_string();
    // 前端可以只拖一个文件、一句话都不写，所以空文本不算错——真正的空消息是
    // 「既没文字也没附件」。
    let audio_dir = state.attachment_audio_dir();
    let attachments = attachment::prepare(attachments.unwrap_or_default(), &audio_dir)
        .map_err(|e| KivaiError::Msg(e.message().to_string()))?;
    if content.is_empty() && attachments.is_empty() {
        return fail("消息是空的。");
    }
    // 基础对话没有读取附件的工具：文本/文档/音频在这里只能是「一段发不出去的引用」。
    // 正常情况下深度AI 关着时添加就已经被拒了（`attach_path`/`attach_bytes`），
    // 这里是第二道闸——比如深度AI 在添加之后、发送之前被关掉。
    if !attachments.texts.is_empty() || !attachments.audios.is_empty() {
        return fail(
            "文本、文档和音频附件要由深度AI 读取/转写，基础对话里用不了。\
             打开深度AI 再发，或者把附件删掉（图片不受影响）。",
        );
    }
    if model.trim().is_empty() {
        return fail("还没选模型。去「设置 → AI模型」里选一个。");
    }
    // 归档项目只读：这条路也不能往归档会话里追加消息（界面上不给入口，但命令还在）。
    state.with_db(|conn| ensure_session_writable(conn, &session_id))?;

    // 会话自己的模型是唯一事实来源：用户在主窗口选了新模型后，另一个窗口
    // （小对话浮窗等）可能还拿着旧副本。这里以会话行为准——别用旧模型跑这一轮，
    // 也不会出现「浮窗用旧模型、主窗口被带回去」。会话还没记过模型（新会话）
    // 才用前端传来的这一份，首轮结束后由 `turn::prepare` 补记进会话。
    let (endpoint_id, model) = state.with_db(|conn| {
        let Some(s) = db::get_session(conn, &session_id)? else {
            return fail("这个会话不见了。");
        };
        Ok(match (s.endpoint_id, s.model) {
            (Some(ep), Some(m)) if !ep.is_empty() && !m.is_empty() => (ep, m),
            _ => (endpoint_id, model),
        })
    })?;

    // 完成提醒的批内计数：这一轮从进入命令到收尾都算「还没跑完」，排队也在内。
    // 成功收尾时再 `mark_success`；最后一条 guard 落下才可能发通知。
    let completion = crate::notify::CompletionGuard::new((*app).clone());

    // 联网开不开。`Some(false)` 才关；缺省按关（老前端不发这个字段时按用户没有
    // 明确打开处理）。和深度那条路同一个默认值：两条路的开关不能各说各的。
    let web_on = web_enabled.unwrap_or(false);

    // 基础对话也走工具循环，但**只挂联网工具和媒体生成工具**，不挂任何本机工具。
    //
    // 两组装不装、各自独立判：联网看开关 + 这个模型有没有被证实「用不了工具」；
    // 媒体看有没有配图像/视频模型 + 同样那份名单。两个 Scope 各记各的——深度AI
    // 的失败不该让基础联网退回预检索，基础联网的失败也不该把媒体工具一起关掉。
    //
    // 媒体运行时**必须在 `turn::prepare` 之前**造好：提示词里说「这一轮有没有生成
    // 能力」和真正发给模型的工具表必须来自同一份判断。它只解析凭据、不碰网络，
    // 所以「先造了但最后没发工具」不会产生任何多余请求。
    // 用户指定 `output_dir` 时的权限档：取用户设置里的**生效值**（深度AI 关着时
    // 完全权限自动落回默认权限）。边界是这条会话的项目目录/全局工作目录。
    let media_mode = state.with_db(|conn| {
        Ok(crate::permission::load(conn).effective(crate::deep::enabled(conn)))
    })?;
    let media_boundary = state
        .with_db(|conn| crate::db::session_root_dir(conn, &session_id))?
        .and_then(|raw| std::fs::canonicalize(raw).ok());
    let media = Arc::new(crate::media::runtime::MediaRuntime::new(
        state.http.clone(),
        session_id.clone(),
        state.media_root(),
        state.default_media_root(),
        crate::media::storage::MediaPolicy {
            mode: media_mode,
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
        attachments.images.clone(),
    ));
    let web_ok =
        web_on && !state.is_unsupported(crate::state::ToolScope::Web, &endpoint_id, &model);
    let media_ok = media.has_any()
        && !state.is_unsupported(crate::state::ToolScope::Media, &endpoint_id, &model);
    let try_tools = web_ok || media_ok;

    // 新一轮的「本轮全部允许」由 `begin_generation` 按会话重置：上一条消息
    // （尤其是深度那条路）点过的旗标不能漏进来。媒体生成也吃这个标志。

    // ── 1. 准备：落库用户消息 → 排队 → 自动压缩 → 读历史 → 读记忆
    //    这一段深度AI 的 agent 循环要走一模一样的，所以放在 `turn` 里共用，
    //    免得两处各写一遍、改动一处时另一处悄悄走样。
    //
    //    **用户消息在排队之前落库**（不是等 `prepare`）：排队和自动压缩都可能被
    //    用户按 Esc 停掉，那时候如果还没落库，输入框已经清空、这句话就丢了。
    //    落库之后再拿名额、跑压缩，中止时历史里至少还有用户刚说的话。
    //
    //    `try_tools` / `media_ok` 只影响提示词里那段能力说明：模型手里有没有
    //    联网工具、有没有生成工具。
    //
    //    分组键和深度那条路同一处算：未分组会话都落在全局工作目录这一组，
    //    不会因为走的是基础命令就各跑各的。
    let group_key = state.with_db(|conn| {
        Ok(crate::deep::gate::group_key(&crate::deep::gate::check(
            conn,
            Some(&session_id),
        )?))
    })?;
    // 这一轮从进入命令到收尾的总耗时，过程头部「已完成，用时…」用的是它，
    // 不是工具耗时之和。
    let turn_started = std::time::Instant::now();
    let turn_guard = state.begin_generation(&session_id, &group_key)?;
    let cancel = turn_guard.cancel.clone();
    // 用户说的这句话先落库。不能放在 `begin_generation` 之前：同一个会话正在生成时
    // 它会直接拒绝，先落库就成了「没发出去却留下一条消息」。
    let user_message_id =
        turn::save_user_message(state, &session_id, &content, &attachments)?;
    let _slot = match state.try_turn_slot(&turn_guard.group_key) {
        Some(slot) => Some(slot),
        None => {
            let _ = on_event.send(StreamEvent::Queued {
                ahead: state.queue_ahead(&turn_guard.group_key),
            });
            Some(state.acquire_turn_slot(&turn_guard.group_key, &cancel).await?)
        }
    };
    // 停止可能恰好和「名额刚好空出来」撞在一起：拿到名额不等于用户还没按停止。
    // 再确认一次，别明明停了还去发请求。用户消息已经落库，停在这里也不会丢。
    if cancel.is_cancelled() {
        return fail("已中断。");
    }
    // 关窗只是藏到托盘，这一轮会在后台继续跑；托盘要能看出「还在生成」。
    // guard 在命令返回的每条路径上还原——完成、报错、取消都算。
    let _generating = crate::tray::GeneratingGuard::new((*app).clone());

    // 召回用的查询向量。深度 AI 关着 / 没配 embedding 时是 `None`，召回自动
    // 降级成关键词 + 近因（见 `memory::recall_deep`）。
    let query_vector = crate::embedding::query_vector(state, &content).await;

    let ctx = turn::prepare(
        state,
        &session_id,
        &endpoint_id,
        &model,
        &content,
        try_tools,
        media_ok,
        // 基础这条路永远不带本机工具（工作目录是基础功能，但基础命令只挂联网；
        // 有工作目录时前端会走深度那条 agent 命令）。提示词要自己交代这一点。
        true,
        &user_message_id,
        true,
        // 基础这条路没有记忆工具，保持现状的全量召回。
        turn::DeepRecall::Full,
        query_vector.as_deref(),
    )?;

    // 只在 `KIVAI_PROMPT_DUMP=<目录>` 时落盘；默认什么都不做。
    crate::prompt_layout::dump_if_enabled(&ctx.prompt, "basic");

    // 预检索用的查询文本。
    let query_text = content.clone();

    // 回退用的一份：工具循环会往它自己那份 `ctx.messages` 里追加助手消息和工具结果。
    // 那些东西（尤其是一串没被执行的模板调用）不该出现在回退后的预检索请求里。
    let mut plain_ctx = ctx.clone();

    // 记忆整理要用的凭据，在 `ctx` 被 move 之前留一份（同深度那条命令）。
    let (protocol, base_url, api_key) = (ctx.protocol, ctx.base_url.clone(), ctx.api_key.clone());
    // 抽取模型只能改动这一轮真正注入过提示词的深度条目。清单也在这里留一份：
    // 后台整理拿不到 `ctx`，而它决定了模型给出的 D# 能映射到哪些真实 id。
    let injected_deep = ctx.injected_deep.clone();

    // ── 2. 流式生成（取消令牌在上面、自动压缩之前就建好了）
    let _ = on_event.send(StreamEvent::Started {
        message_id: db::new_id(),
    });

    let mut turn_result: BasicTurn;
    // 这一轮是不是被本地能力缓存直接挡下的（挡下时不重复记失败，否则提示会一层层叠上去）。
    let mut cached_hit = false;

    // 媒体工具写到用户指定目录的文件在这里攒着。声明在分支外面：工具循环在
    // `try_tools` 那一支里跑，登记要等到正文落库之后才做。
    let outputs = crate::deep::output::OutputBuffer::new();

    // 上一次真的发过请求、结论是「这个模型不能聊天」时，这一轮连请求都不发：
    // 直接把服务商原话摆出来（见 `chat_capability`）。
    // 判据只认模型能力问题，Key/余额/限流那种失败不会记进来。
    let cached_failure = crate::chat_capability::failure(&base_url, protocol, &model);

    if let Some(message) = cached_failure {
        cached_hit = true;
        turn_result = BasicTurn::cached_failure(message);
    } else if try_tools {
        // 工具表**按实际发得出去的组拼**，不再无条件挂联网工具：只配了图像模型时，
        // 这一轮就该是一张只有媒体工具的表。
        let mut tools: Vec<Arc<dyn crate::tools::Tool>> = Vec::new();
        // 模型编出来的工具名按哪一层记账：有联网就记联网（它仍是基础对话的主能力），
        // 否则记媒体。
        let default_source = if web_ok {
            // 联网运行时：和深度那条路**同一个类型、同一套搜索/抓取/闸门/预算**，
            // 区别只是这里不设预检索的 90 秒总时限（模型自己决定查几次）。
            let web = Arc::new(web_runtime(state, &ctx, &model, &endpoint_id, cancel.clone()));
            tools.extend(crate::web::tools::tools(web));
            ToolSource::Web
        } else {
            ToolSource::Media
        };
        if media_ok {
            tools.extend(crate::media::tools::tools(media.clone()));
        }
        // 取回工具在有工具时就挂上：本轮已定稿的轮次会及时落库，新会话第一轮
        // 中途也能取回。基础路径只认 Web/Media，本机工具的结果一条不露。一个工具
        // 都没有时不挂：否则普通对话会凭空多出工具循环，甚至把模型的能力缓存
        // 记成「不支持工具」。
        if !tools.is_empty() {
            tools.push(Arc::new(crate::tools::ReadToolResult::new(
                state.archives(&session_id, false),
                default_source,
            )));
        }
        let toolset = ToolList::new(tools);
        // `tools()` 只在对应角色配好时才给工具，这里只是照「真正发出去的那一份」记账。
        let tools_sent = !ToolBox::is_empty(&toolset);
        let media_sent = media_ok;


        // 基础这条路原来恒用 `DenyAll`：联网工具不需要确认，所以从没人被问到。
        // 现在媒体工具默认要确认，于是只在真的发出媒体工具时才换成真正的
        // `FrontendConfirmer`；只挂联网时保持原样，行为一点不变。
        //
        // 这是 `commands.rs` 对 deep 的一个**明确例外**（和 `turn.rs` 那几处一样）：
        // 确认框那一半本来就只住在深度的命令里，基础路要复用它，只能把类型开成
        // `pub(crate)`。等哪天确认机制搬进中立层，这条例外就该删掉。
        static DENY: DenyAll = DenyAll;
        let media_confirmer = media_sent.then(|| {
            crate::deep::commands::FrontendConfirmer::new(state, &on_event)
                .with_session(&session_id)
        });
        let turn_sink = ToolTurnSink::new(state, &session_id, &user_message_id);
        let summary_sink = SessionSummarySink::new(state, &session_id);
        let env = crate::agent::AgentEnv {
            confirmer: match &media_confirmer {
                Some(c) => c as &dyn crate::tools::confirm::Confirmer,
                None => &DENY as &dyn crate::tools::confirm::Confirmer,
            },
            // 空路径：没有本机工具，备份那一步永远走不到（和 `ToolCtx::reading` 同理）。
            backup_dir: std::path::Path::new(""),
            // 基础这条路没有工作目录，也没有会改文件的工具；检查点只属于深度AI。
            checkpoints: None,
            background_tasks: None,
            verify: None,
            apps: &[],
            tools: &toolset,
            default_source,
            // 基础这条路没有 `kivai_output` 工具；但媒体工具写到用户指定目录的
            // 文件仍然要登记成产出，所以缓冲照样递进去。
            outputs: Some(&outputs),
            // 规划只属于深度AI；基础对话没有计划，也没有 `kivai_plan`。
            plan: None,
            // 外部派活同样只属于深度AI 的主对话。
            relay: None,
            // 基础对话永远看不到用户浏览器页面——`kivai_read_page` 不在这一路工具表里，
            // 这里给 `None` 是第二道保险。
            page: None,
            // 浏览器控制只属于深度AI 的完全权限轮次，基础这条路没有。
            browser: None,
            // 联网工具是只读的，媒体工具也不按权限档过滤（默认都会单独确认）；
            // 三档权限在这一路本来就该等价。
            mode: crate::permission::PermissionMode::Default,
            turn_sink: Some(&turn_sink),
            summary_sink: Some(&summary_sink),
            // 基础这条路没有本机文件工具，读状态用不上。
            read_state: None,
            attachments: None,
            // 文字识别只挂在本机工具上；基础这一路只有联网/媒体工具，给 `None`。
            ocr: None,
            audio_asr: None,
        };

        let out = crate::agent::run(
            &state.http,
            ctx,
            &model,
            // 没有工作目录：联网工具的 `is_local() == false`，照常能跑。
            None,
            &env,
            &on_event,
            cancel.clone(),
        )
        .await;

        // 这个模型不认 API 级的 `tools`（服务商 400），或者把调用写成了正文
        // （`text_shaped_tool_call`，见 `provider` 上那段实测原文）。两种都说明
        // 「这个模型用不了工具循环」，于是**记进名单、这一轮退回预检索**：
        // 用户仍然拿得到回答，只是模型不能自己决定再查一次；下一轮起直接走预检索，
        // 不再每轮都试一次。
        let unsupported = tools_sent
            && (out.error.as_deref().is_some_and(provider::tools_unsupported)
                || out.text_tool_call.is_some());

        // 还有一种「带工具的这一次没成」：错误看起来是模型本身不能聊天（比如
        // 用户把图像模型选成了对话模型）。也要退回**不带工具**的一轮——用户要的
        // 就是「照常发一次 /chat/completions」：如果它只是不认工具，这一次会成功；
        // 如果它真不能聊天，这一轮会拿到真正的原话，能力缓存也记在这次干净的
        // 请求上，而不是把「工具被拒」误记成「模型不能聊天」。
        let model_maybe_unavailable =
            tools_sent && out.error_kind == FailureKind::ModelUnavailable;

        if unsupported || model_maybe_unavailable {
            // 只标记**这一轮真正发出去的那几组**：把一个没发过的组也记进去，下一轮
            // 它就连试都试不了了，而这份名单用户在界面上删不掉。
            //
            // 只有服务商明说「不支持工具」才记名单。`model_maybe_unavailable` 只是
            // 「这一次看起来不能聊天」，退回普通对话之后可能成功——那就说明模型
            // 是能聊的，不该被关进这份删不掉的名单。
            if unsupported {
                if web_ok {
                    state.mark_unsupported(crate::state::ToolScope::Web, &endpoint_id, &model);
                }
                if media_sent {
                    state.mark_unsupported(crate::state::ToolScope::Media, &endpoint_id, &model);
                }
            }
            turn::refresh_system_prompt(state, &mut plain_ctx, &endpoint_id, false, false, &model)?;
            let (plain, plain_traces, plain_segments, plain_outputs) = run_plain(
                state,
                &session_id,
                plain_ctx,
                &model,
                web_on,
                &endpoint_id,
                &query_text,
                &on_event,
                cancel.clone(),
            )
            .await;
            // 失败那次尝试里真跑过的联网查询也留着：它们确实发生过，用户重开界面
            // 后能看到这一轮查过什么。
            let mut traces = out.traces;
            traces.extend(plain_traces);
            // 失败那次尝试里已经流出来的段落也要保住，接在回退这一轮的段落前面。
            let mut segments = out.segments;
            segments.extend(plain_segments);
            // 失败那次尝试里**已经生成的图**也要保住：它已经显示给用户了，
            // 回退重写的那一轮正文不会把它再生成一遍。
            turn_result = BasicTurn::from_plain(plain, traces, segments, out.images);
            // 工具循环里已经定稿的轮次由 sink 及时落库了，这里只保留预检索自己的
            // 界面输出和工具链表头 id。
            turn_result.tool_outputs = plain_outputs;
            turn_result.tool_turn_row_id = out.tool_turn_row_id;
        } else {
            turn_result = BasicTurn::from_agent(out, tools_sent);
        }
    } else {
        let (plain, traces, segments, plain_outputs) = run_plain(
            state,
            &session_id,
            plain_ctx,
            &model,
            web_on,
            &endpoint_id,
            &query_text,
            &on_event,
            cancel.clone(),
        )
        .await;
        // 纯对话这条路没有本机工具（可能先联网查过），也就不可能有图。
        turn_result = BasicTurn::from_plain(plain, traces, segments, Vec::new());
        turn_result.tool_outputs = plain_outputs;
    }

    // 记下这一轮的结论。成功的也记（用户要的是「成功/失败都记下来」），失败只记
    // 「这个模型不能聊天」那一类——Key、余额、限流、网络问题记下来会在用户改好
    // 配置之后继续挡着他。被缓存挡下的那一轮不重复记。
    if !cached_hit {
        if turn_result.error.is_none() {
            crate::chat_capability::record_success(&base_url, protocol, &model);
        } else if turn_result.error_kind == FailureKind::ModelUnavailable
            && let Some(msg) = turn_result.error.as_deref()
        {
            crate::chat_capability::record_failure(&base_url, protocol, &model, msg);
        }
        // 临时或配置类的失败：不记，下一轮照常再试。
    }

    // 报错只留服务商原话，不再附加「去设置里改用途 / 换对话模型」那类提示文案。

    // ── 3. 收尾：无论成功失败，已经生成的内容都要保住
    //
    // 用户按了中断。provider 中断时返回 Ok（带着已生成的那半截），所以这里必须
    // 单独认一下，否则会给前端发一个「生成完成」——半截回答被当成完整回答，
    // 而且「上一轮到底跑完没有」这件事在以后加功能时会被误判。
    let cancelled = cancel.is_cancelled();
    let succeeded = turn_result.error.is_none();

    // 这一轮有没有**编出来的工具痕迹**。两条路的判据刻意不同：
    //
    // - 走过工具循环（`tools_sent`）：模型手里真有那两个工具，`turn::tool_echo`
    //   那套「名字对不上就是编的」会误伤它复述真实结果的正文。这里只信循环自己
    //   认出来的 `text_tool_result`（这一轮 `tool_calls` 是空的，却交了一份结果）。
    // - 普通那条路（没有工具）：沿用原来那两道判据——`turn::tool_echo`（名字对得上
    //   才算）和 `tagged_tool_call`（这一轮一个工具都没有，带标签的调用一定是编的）。
    //
    // 被中断的那一轮不看——半截正文里出现什么都不奇怪。
    let mut faked = false;
    let mut text = turn_result.text.clone();

    if turn_result.tools_sent {
        if let Some(fake) = &turn_result.text_tool_result {
            // 和深度那条路同一个落点：正文**保留**（那串假结果后面常常还跟着一段
            // 真回答，撤掉就是删用户的内容），只在末尾点破。
            text.push_str(&provider::as_reply_note(&provider::text_tool_result_hint(
                &fake.tool,
                &fake.excerpt,
            )));
            faked = true;
        }
    } else {
        let faked_tool = (!cancelled).then(|| turn::tool_echo(&turn_result.text)).flatten();
        let faked_call = (!cancelled && faked_tool.is_none())
            .then(|| provider::tagged_tool_call(&turn_result.text))
            .flatten();
        faked = faked_tool.is_some() || faked_call.is_some();

        // 落库的正文 = 模型说的 + 该添在末尾的那段说明（`turn::text_for_save`）。
        //
        // 说明的来源：这一轮没有本机工具、而这句话像是在要求动他电脑（指路：去
        // 通用设置配工作目录，项目会话则是去打开深度AI）；或者上面认出了编出来的
        // 工具痕迹（点破它，那段就是假的）。
        //
        // **必须和正文一起落库**。用户 2026-10-16 定的：这类提示就该在回复里。
        // 原来挂在底部横幅上，那样有两个毛病：同一个屏幕上会两处各说各的（横幅写
        // 「它看不到你的文件」、正文里摆着一份编出来的清单），而且横幅活不过一次
        // 重开——偏偏用户是重开之后才会照着那句话去设置里找开关。
        text = state.with_db(|conn| {
            Ok(turn::text_for_save(
                conn,
                &session_id,
                &turn_result.text,
                needs_computer,
                faked_tool.as_deref(),
                faked_call.as_deref(),
            ))
        })?;
    }

    // 正文为空、但这一轮真的产出了媒体时，补一句再落库。`save_assistant` 对空正文
    // **什么都不存**，不补的话图片和视频入口只活在这一次界面里，重开就没了。
    // 只在真有产物时才补——普通工具轮次「空正文不落库」的老行为不变。
    if text.trim().is_empty()
        && let Some(note) = turn::media_output_note(&turn_result.traces, &turn_result.images)
    {
        text = note.to_string();
    }

    // 正文末尾被追加了说明（编造痕迹点破 / 媒体产物提示）时，段落也要带上它，
    // 否则界面按段落渲染会少掉这几句。只在确实是「原正文 + 尾巴」时补。
    if let Some(note) = text.strip_prefix(turn_result.text.as_str())
        && !note.trim().is_empty()
    {
        match turn_result.segments.last_mut() {
            Some(MessageSegment::Text { text: last }) => last.push_str(note),
            _ => turn_result.segments.push(MessageSegment::Text {
                text: note.to_string(),
            }),
        }
    }

    // 这一轮助手消息究竟有没有落库。后面判断工具回放记录是「未完成」还是
    // 「已收尾」要看它：空正文的轮次什么都不存，那也算没跑完。
    let elapsed_ms = turn_started.elapsed().as_millis() as u64;
    let turn_meta = (if cancelled {
        crate::domain::TurnMeta::stopped(elapsed_ms)
    } else if let Some(message) = turn_result.error.as_deref() {
        crate::domain::TurnMeta::failed(Some(message.to_string()), Some(elapsed_ms))
    } else if turn_result.stats.is_none() || text.trim().is_empty() {
        crate::domain::TurnMeta::failed(
            Some("这一轮没有产生任何内容。".into()),
            Some(elapsed_ms),
        )
    } else {
        crate::domain::TurnMeta::done(elapsed_ms)
    })
    .with_rounds(turn_result.rounds);
    let traces = (!turn_result.traces.is_empty()).then_some(turn_result.traces.as_slice());
    let segments = (!turn_result.segments.is_empty()).then_some(turn_result.segments.as_slice());
    let thinking = (!turn_result.thinking.is_empty()).then_some(turn_result.thinking.as_str());

    // 失败和停止时即使正文为空也落一条占位助手消息：过程头部要显示
    //「已停止 / 出错」，重开界面后还得看得到。空正文占位只给人看，回放给模型
    // 前会被 `turn::history_for_model` 滤掉。
    let saved: Option<Message>;
    if let Some(message) = turn_result.error.clone() {
        saved = turn::save_assistant(
            state,
            &session_id,
            Some(&endpoint_id),
            &model,
            &text,
            thinking,
            turn_result.stats.as_ref(),
            traces,
            segments,
            // 失败前已经生成/截到的图照样落库：它们已经显示给用户了。
            &turn_result.images,
            Some(&turn_meta),
        )?;
        if !cancelled {
            let _ = on_event.send(StreamEvent::Failed {
                message,
                finish: turn_result.finish,
            });
        }
    } else {
        saved = turn::save_assistant(
            state,
            &session_id,
            Some(&endpoint_id),
            &model,
            &text,
            thinking,
            turn_result.stats.as_ref(),
            traces,
            segments,
            &turn_result.images,
            Some(&turn_meta),
        )?;

        // 被中断时不发终止事件：前端收尾时会重新从库里读一遍，那半截回答照样会
        // 显示出来，过程头部按 `turn_meta` 显示「已停止」。
        //
        // 认出编了东西的那一轮**也发 `Done`**：那句「上面那段是编的」已经跟着正文
        // 一起落库、一起显示，这里再发一个 `Failed` 就等于同一句话在界面上出现两遍。
        // 要防的是「用户别当真」，不是这一轮的成败：统计照样是有效的。
        if !cancelled {
            if text.trim().is_empty() {
                let _ = on_event.send(StreamEvent::Failed {
                    message: "这一轮没有产生任何内容。".into(),
                    finish: turn_result.finish,
                });
            } else {
                match turn_result.stats {
                    Some(stats) => {
                        let _ = on_event.send(StreamEvent::Done {
                            stats,
                            finish: turn_result.finish,
                        });
                        // 只有真的落了一条助手消息的成功轮次才算「完成」。
                        if saved.is_some() {
                            completion.mark_success(&session_id);
                        }
                    }
                    None => {
                        // 一次都没成功时不会有统计。正常收工时它必然有值，这条兜底
                        // 只是不让人看到一个「什么都没发生」的成功。
                        let _ = on_event.send(StreamEvent::Failed {
                            message: "这一轮没有产生任何内容。".into(),
                            finish: turn_result.finish,
                        });
                    }
                }
            }
        }
    }

    // 预检索/普通对话的界面输出：和正文一起保留，重开消息后仍能展开看结果。
    if saved.is_some() && !turn_result.tool_outputs.is_empty() {
        save_ui_tool_outputs(state, &session_id, &turn_result.tool_outputs);
    }

    // ── 3.4 产出落库
    //
    // 媒体工具写到用户指定目录的文件在这里登记（基础对话没有 `kivai_output`，
    // 但产出列表和深度AI 是同一张表）。正文为空、没落助手消息时照样登记，
    // 只是列表里点不回「哪一轮」。
    let drafts = outputs.drain();
    if !drafts.is_empty() {
        let message_id = saved.as_ref().map(|m| m.id.clone());
        state.with_db(|conn| {
            crate::deep::output::persist(conn, &session_id, message_id.as_deref(), &drafts)
        })?;
    }

    // ── 3.5 工具回放与归档登记
    //
    // 真执行过的调用**每一轮都落库**：
    //  · 没正常收尾（被停、出错、连助手消息都没落库）→ `incomplete=1`，下一句
    //    接着做时成对回放；
    //  · 正常收尾 → `incomplete=0`：每个完成轮在自己的预算内原文回放，超出的
    //    更早 API 轮只留元数据，需要时用 `kivai_tool_result` 按句柄取回。
    //
    // 工具链轮次在循环里已经逐轮落库；这里只收尾：正常完成时把会话里更早的
    // 未完成链标成完成，空表头（一次工具都没跑）直接删掉。
    let incomplete = turn_meta.status != "done" || saved.is_none();
    if let Err(e) = state.with_db(|conn| {
        db::finish_tool_turn(
            conn,
            &session_id,
            &turn_result.tool_turn_row_id,
            !incomplete,
        )
    }) {
        eprintln!("[回放] 工具链收尾失败：{e}");
    }

    // 被用户中断时不整理记忆——半截对话提炼出来的东西没意义。
    // 认出来编了东西的那一轮也不整理：这一轮的内容里有一段是假的，不值得抽成记忆
    // （深度那条路对同样的情形也是这么处理的）。整理只推进到游标，这一轮没整理
    // 的消息会留在游标之后，下一轮成功整理时一起看进去，不会漏。
    if !cancelled && succeeded && !faked {
        // 整理完成（含 flush）之后，`spawn_organize` 自己会触发做梦。这里不再
        // 紧接着 spawn——那样实际是并发，梦境会看不到这一轮刚落下的日常行。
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
        // 跳过的原因也要留下：否则面板上那句「上次整理 · 新增 0 条」会一直
        // 挂着一个这一轮根本没产生的结论。
        let why = if cancelled {
            "这一轮被你中断了，半截对话提炼出来的东西没意义"
        } else if !succeeded {
            "这一轮出错了，生成的内容可能不完整"
        } else {
            "这一轮的正文里有编造的工具痕迹（模型写了工具调用或结果），那部分不该沉淀成记忆"
        };
        record_organize_skipped(&state.db, why);
    }

    Ok(())
}

/// 基础对话的「预检索 + 普通一次请求」那条路。
///
/// 三种情况会走到这里：联网关着、模型已知不支持工具调用、工具循环被证实用不了之后
/// 的回退。查不到、超时、被中断都**不拦**这一轮：预检索里的失败只记进轨迹，
/// 回答照常生成（最多是没有资料）。联网是加分项，不是前置条件。
///
/// 返回的轨迹要和 `Result` 分开：请求失败时，失败前查到的资料仍然要落库。
/// 内容段落也一样——流中途失败时，已经显示给用户的半截正文要能按原顺序落库。
#[allow(clippy::too_many_arguments)]
async fn run_plain(
    state: &AppState,
    session_id: &str,
    mut ctx: turn::TurnContext,
    model: &str,
    web_on: bool,
    endpoint_id: &str,
    content: &str,
    on_event: &Channel<StreamEvent>,
    cancel: tokio_util::sync::CancellationToken,
) -> (
    Result<provider::ChatOutcome>,
    Vec<ToolTrace>,
    Vec<MessageSegment>,
    Vec<crate::domain::ToolOutputRecord>,
) {
    // 这条路**不发工具声明**。历史里回放进来的成对工具调用/结果对这样一个模型
    // 没有用，而且不支持 tools 的服务商可能直接 400——统一摘掉，只留正文对话。
    // （回放块就是 `assistant(tool_calls)` + `tool`，按这两个特征识别；那段
    // 「下面是过去的工具记录」的说明也一起摘掉，否则它会指向不存在的内容。）
    // `origins` 和 `messages` 一一对应，过滤时同步保留，后面轮内压缩要用它算游标。
    let old_messages = std::mem::take(&mut ctx.messages);
    let old_origins = std::mem::take(&mut ctx.origins);
    let mut kept_messages = Vec::with_capacity(old_messages.len());
    let mut kept_origins = Vec::with_capacity(old_messages.len());
    for (i, m) in old_messages.into_iter().enumerate() {
        let keep = m.role != "tool"
            && m.tool_calls.is_none()
            // 自动追加的记忆更新/回放说明是 user 角色的历史外壳，基础路径把回放块
            // 摘掉之后留着它只会指向不存在的内容，一起摘掉。
            && !(m.role == "user"
                && crate::context_snapshot::is_append_content(&m.content));
        if keep {
            kept_messages.push(m);
            kept_origins.push(
                old_origins
                    .get(i)
                    .cloned()
                    .unwrap_or(crate::turn::MessageOrigin::Synthetic),
            );
        }
    }
    ctx.messages = kept_messages;
    ctx.origins = kept_origins;
    if ctx.origins.len() != ctx.messages.len() {
        ctx.origins
            .resize(ctx.messages.len(), crate::turn::MessageOrigin::Synthetic);
    }
    if let Some(sys) = ctx.messages.first_mut() {
        sys.content = crate::turn::strip_replay_note(&sys.content);
        // 老会话的工具摘要段也摘掉：它写着「重新调用对应工具」，而这一轮
        // 一个工具都没有。这一段永远在末尾，找到标题就整段截掉。12-14 起它
        // 走请求尾部（`Section::is_tail`），下面补尾部时还要再摘一次。
        sys.content = crate::turn::strip_legacy_tools(&sys.content).to_string();
    }

    let mut web_traces = Vec::new();
    let mut web_outputs = Vec::new();

    if web_on {
        let web =
            web_runtime(state, &ctx, model, endpoint_id, cancel.clone()).with_prestep_deadline();
        let pre = crate::web::prestep(&web, content, on_event).await;
        web_traces = pre.traces;
        web_outputs = pre.tool_outputs;
        let mut had_context = false;
        if let Some(context) = pre.context {
            crate::web::inject_context(&mut ctx.messages, &context);
            had_context = true;
        }
        // **这一句是给模型的状态说明**。`memory::NO_TOOLS_NOTE` 说的是「没有工具」，
        // 而模型会把它扩大成「联网也不可用」——2026-10-18 实测就回了「这一轮我确实
        // 没有任何可调用的工具，看不到联网能力」，可同一轮下面明明挂着搜索和抓取
        // 的轨迹。联网和深度AI 是两个开关：这里把「联网这一半到底做没做」说清楚，
        // 让它别再把两者混成一件事。
        crate::web::append_system(
            &mut ctx.messages,
            if had_context {
                "\n\n（这一轮发消息前已经联网查过，资料见上面的 `<web_context>`。\
                 你没有可调用的工具，但**联网能力是开着的**；不要说「联网调不了」\
                 或「我没有联网能力」，也不要假装再搜一次。资料里没有的就直说没有。）"
            } else {
                "\n\n（这一轮联网开关是开着的，发消息前已经查过，但没有拿到可用资料，\
                 或者这句话不需要查。你没有可调用的工具，但**不要说「联网调不了」\
                 或「我没有联网能力」**；也不要承诺「再搜一次」。资料里没有的就直说没有。）"
            },
        );
    }

    // 每轮会变的记忆/历史说明在 `prepare` 里被挪出了 system，agent 循环把它
    // 补在每条请求的末尾；这条路只发一次请求，同样补在最后。放这里而不是拼回
    // system：位置和循环那条路一致，换协议时行为也不分叉。尾部单独交给压缩，
    // 不混进历史，也不参与摘要改写。
    let mut tail: Vec<crate::domain::ChatMessage> = Vec::new();
    if let Some(note) = ctx.tail_note.as_deref() {
        // 回放说明和元数据都在尾部，但这条路没有工具和回放块：两段都要摘掉。
        let note = crate::turn::strip_replay_note(crate::turn::strip_legacy_tools(note));
        let note = note.trim_end();
        if !note.trim().is_empty() {
            tail.push(crate::domain::ChatMessage::system(note));
        }
    }

    // 和 agent 循环共用同一条自动会话压缩：发请求前检查阈值，超了就把较早的
    // 内容（含本轮用户消息之前的历史）折成摘要，摘要落库并替换 `messages[1]`。
    // 基础路径没有工具声明，也没有实测基线，按保守估算判断。
    let summary_sink = SessionSummarySink::new(state, session_id);
    let reads = state.read_state(session_id);
    let compact_result = crate::compact::maybe_compact_turn(
        &state.http,
        ctx.protocol,
        &ctx.base_url,
        &ctx.api_key,
        model,
        &mut ctx.messages,
        &mut ctx.origins,
        &ctx.anchor_message_id,
        None,
        Some(&summary_sink),
        Some(reads.as_ref()),
        &tail,
        None,
        ctx.summary.as_deref(),
        ctx.context_window,
        ctx.max_tokens,
        None,
        false,
        &cancel,
        on_event,
    )
    .await;
    match compact_result {
        Ok(crate::compact::InRunAction::Compacted(done)) => {
            ctx.summary = Some(done.summary);
            // 前缀已经被摘要改写，不能再拿压缩前的上一请求算缓存命中。
            ctx.prev_request = None;
        }
        Ok(_) => {}
        Err(e) => {
            if cancel.is_cancelled() {
                // 取消会让下面的请求立即失败，统一走已有的取消错误路径。
            } else {
                eprintln!("[compact] 基础对话自动压缩跳过：{e}");
            }
        }
    }
    ctx.messages.extend(tail.iter().cloned());

    // 「上下文用量」的构成也要在这一路记。摘要按实际发出去的 `messages[1]`
    // 整条计（含最近文件/归档边界/继续指令），和 agent 循环口径一致。
    let summary_tokens = ctx
        .messages
        .get(1)
        .filter(|m| m.role == "system")
        .map(|m| crate::tokens::approx_tokens(&m.content))
        .unwrap_or(0);
    let breakdown =
        crate::agent::context_breakdown(&ctx.messages, None, summary_tokens, ctx.roster_tokens);

    let key_opt = turn::opt_key(&ctx.api_key);
    // 预检索的每个网页工具各占一个工具块，所以正文从它们之后开始编号——
    // 不偏移的话，第一个正文块会和第一个网页工具撞号，界面上的顺序就乱了。
    let mut stream = crate::stream_segments::SegmentStream::new(web_traces.len(), on_event);
    let mut out = provider::chat_stream_collect(
        &state.http,
        ctx.protocol,
        provider::ChatRequest {
            base_url: &ctx.base_url,
            api_key: key_opt,
            model,
            messages: &ctx.messages,
            thinking: ctx.thinking,
            // 普通这条路不带工具：要么联网关着，要么这个模型已经被证实用不了工具调用。
            tools: None,
            context_window: Some(ctx.context_window),
            max_tokens: ctx.max_tokens,
        },
        &mut stream,
        cancel,
    )
    .await;
    let (segments, _) = stream.finish();
    if let Ok(outcome) = &mut out {
        // 普通对话不走 `agent::Acc`，但同样是一次请求；接同一套缓存漏命中统计，
        // 否则纯对话轮次永远显示「—」。
        let mut scan = CacheScan::new(ctx.prev_request);
        scan.observe_stats(&mut outcome.stats);
        outcome.stats.context_breakdown = Some(breakdown);
    }
    (out, web_traces, segments, web_outputs)
}

/// 建一个联网运行时。基础对话的两条路（工具循环、预检索）用的是同一份构造。
fn web_runtime(
    state: &AppState,
    ctx: &turn::TurnContext,
    model: &str,
    endpoint_id: &str,
    cancel: tokio_util::sync::CancellationToken,
) -> crate::web::WebRuntime {
    // 「对话模型是不是在本机跑」得单独查一次——`turn::prepare` 不回报这个。
    // 它只影响「没配提炼器时要不要让对话模型自己判断这句该不该查」：
    // 本地模型跑一次分类要好几秒，不值得（见 `web::decide`）。
    let chat_local = state
        .with_db(|conn| {
            Ok(db::get_endpoint(conn, endpoint_id)?
                .is_some_and(|e| provider::is_local_base(&e.base_url)))
        })
        .unwrap_or(false);
    crate::web::WebRuntime::new(
        state,
        crate::web::ChatCreds {
            llm: crate::web::Llm {
                protocol: ctx.protocol,
                base_url: ctx.base_url.clone(),
                api_key: ctx.api_key.clone(),
                model: model.to_string(),
            },
            local: chat_local,
        },
        cancel,
    )
}

/// 基础这条路一轮的产出。**成功和失败共用一个形状**，和 `agent::AgentOutcome` 对齐。
struct BasicTurn {
    text: String,
    thinking: String,
    /// 按真实顺序排好的内容块，界面按它渲染。
    segments: Vec<MessageSegment>,
    stats: Option<GenStats>,
    finish: FinishReason,
    traces: Vec<ToolTrace>,
    /// 预检索/普通对话的完整工具输出（只给界面展开单步看，和上下文管理无关）。
    tool_outputs: Vec<crate::domain::ToolOutputRecord>,
    /// 本轮提前生成的 `tool_turns` 行 id（见 `AgentOutcome::tool_turn_row_id`）。
    tool_turn_row_id: String,
    /// 这一轮实际发起的模型请求数，见 `AgentOutcome::rounds`。
    rounds: usize,
    /// 走过工具循环时，模型「没调工具却交了一份结果」的那一份。只在 `tools_sent`
    /// 为真时有意义。
    text_tool_result: Option<crate::agent::FakeToolResult>,
    error: Option<String>,
    /// 出错时服务商给的结构化分类（见 [`crate::error::FailureKind`]）。
    /// 能力缓存和溢出判断读它，不再从 `error` 文案里反解。
    error_kind: FailureKind,
    /// 这一轮**真正发出去**的工具（联网工具）。决定收尾时用哪一套「编造痕迹」判据。
    tools_sent: bool,
    /// 这一轮要落进 `message_images` 的图。
    ///
    /// 包含两类：工具截/读给模型看的图，以及图像模型生成、只给用户看的图
    /// （`ImageSource::Generated`）。生成图**不回灌**给对话模型，但一定要落库，
    /// 否则它在聊天里显示一次、重开就没了。
    images: Vec<crate::capture::CapturedImage>,
}

impl BasicTurn {
    /// 没有发请求的一轮：上一次已经证明这个模型不能聊天。
    ///
    /// 正文、轨迹、图片都是空的——这一轮确实什么都没产生。错误文案只留服务商原话；
    /// 原话是上一次真实请求的返回，不是这次编的。
    fn cached_failure(message: String) -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            segments: Vec::new(),
            stats: None,
            finish: FinishReason::Unknown,
            traces: Vec::new(),
            tool_outputs: Vec::new(),
            tool_turn_row_id: String::new(),
            rounds: 0,
            text_tool_result: None,
            error: Some(message),
            error_kind: FailureKind::ModelUnavailable,
            tools_sent: false,
            images: Vec::new(),
        }
    }

    fn from_agent(out: crate::agent::AgentOutcome, tools_sent: bool) -> Self {
        Self {
            text: out.text,
            thinking: out.thinking,
            segments: out.segments,
            stats: out.stats,
            finish: out.finish,
            traces: out.traces,
            tool_outputs: Vec::new(),
            tool_turn_row_id: out.tool_turn_row_id,
            rounds: out.rounds,
            text_tool_result: out.text_tool_result,
            error: out.error,
            error_kind: out.error_kind,
            tools_sent,
            images: out.images,
        }
    }

    fn from_plain(
        out: Result<provider::ChatOutcome>,
        traces: Vec<ToolTrace>,
        segments: Vec<MessageSegment>,
        images: Vec<crate::capture::CapturedImage>,
    ) -> Self {
        // 预检索的网页工具先于正文发生，所以排在段落最前面。
        let web: Vec<MessageSegment> = traces
            .iter()
            .map(|t| MessageSegment::Tool { id: t.id.clone() })
            .collect();
        let web_count = web.len();
        match out {
            Ok(o) => {
                // 撞到长度上限 / 内容审核时，正文照常保留（那是真吐出来的），
                // 但必须补一句「不完整」——否则半截话会被当最终回答。
                // 带上 usage：长度截断时能说清是被思考吃光了预算。
                let error = provider::truncated_note_for(o.finish, Some(&o.stats));
                let mut ordered = web;
                ordered.extend(segments);
                // 事件层一个字都没收到但正文有值（兼容最老路径/异常实现）：
                // 补一块，界面按段落渲染时不会把正文漏掉。
                if ordered.len() == web_count && !o.text.trim().is_empty() {
                    ordered.push(MessageSegment::Text {
                        text: o.text.trim().to_string(),
                    });
                }
                let thinking = o.thinking_text();
                Self {
                    text: o.text,
                    thinking,
                    segments: ordered,
                    stats: Some(o.stats),
                    finish: o.finish,
                    traces,
                    tool_outputs: Vec::new(),
                    tool_turn_row_id: String::new(),
                    rounds: 1,
                    text_tool_result: None,
                    error,
                    error_kind: FailureKind::Other,
                    tools_sent: false,
                    images,
                }
            }
            Err(e) => {
                // 失败前可能已经吐了半截正文，不能跟着错误一起扔掉。
                let text = turn::partial_of(&e);
                let mut ordered = web;
                ordered.extend(segments);
                if ordered.len() == web_count && !text.trim().is_empty() {
                    ordered.push(MessageSegment::Text {
                        text: text.trim().to_string(),
                    });
                }
                Self {
                    text,
                    thinking: String::new(),
                    segments: ordered,
                    stats: None,
                    finish: FinishReason::Unknown,
                    traces,
                    tool_outputs: Vec::new(),
                    tool_turn_row_id: String::new(),
                    rounds: 1,
                    text_tool_result: None,
                    error_kind: e.failure_kind(),
                    error: Some(e.to_string()),
                    tools_sent: false,
                    images,
                }
            }
        }
    }
}

/// `open_media` / `media_audio_data` 共用的路径校验。
///
/// 路径来自工具轨迹（`ToolTrace.artifact`），而那是工具写下、又被序列化进
/// `tools_json` 的字符串。前端传回来的东西一律当成不可信：这里重新 canonicalize
/// 一遍，要求它**真的存在**、扩展名在白名单内，并且属于下面两类之一：
///
/// - 在媒体根（`media_root`）里面：默认目录里的图片/视频/配音；
/// - 是登记过的产出或媒体索引里的路径：用户指定目录里的原件在媒体根外面，
///   但它确实是 Kivai 生成并记下来的。
///
/// 比较时两边都 canonicalize 再转小写字符串：Windows 路径大小写不敏感，
/// 而 `C:\...\media-other` 不能命中 `C:\...\media`，所以前缀必须带分隔符。
fn checked_media_path(
    state: &AppState,
    path: &str,
    allowed_ext: &[&str],
) -> Result<std::path::PathBuf> {
    let real = std::path::Path::new(path)
        .canonicalize()
        .map_err(|_| KivaiError::Msg("这个媒体文件已经不在原来的位置了。".into()))?;
    let root = state
        .media_root()
        .canonicalize()
        .map_err(|_| KivaiError::Msg("还没有生成过媒体文件。".into()))?;

    let real_key = real.to_string_lossy().to_lowercase();
    let mut root_key = root.to_string_lossy().to_lowercase();
    if !root_key.ends_with(std::path::MAIN_SEPARATOR) {
        root_key.push(std::path::MAIN_SEPARATOR);
    }
    if !real_key.starts_with(&root_key) {
        // 用户指定目录里的产出不在媒体根下面。两个键都查一遍：`real` 带
        // `\\?\` 前缀（canonicalize 的结果），原始字符串不带。登记时两种形状
        // 都可能出现，不能只认一种。
        let plain = std::path::Path::new(path);
        let recorded = state.with_db(|conn| {
            Ok(db::is_recorded_media_path(conn, &crate::deep::output::key_of(&real))?
                || db::is_recorded_media_path(conn, &crate::deep::output::key_of(plain))?)
        })?;
        if !recorded {
            return Err(KivaiError::Msg(
                "只能打开 Kivai 生成或登记过的媒体文件。".into(),
            ));
        }
    }

    let ext = real
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !allowed_ext.contains(&ext.as_str()) {
        return Err(KivaiError::Msg("这个文件类型不能直接打开。".into()));
    }
    Ok(real)
}

/// 用默认程序打开一个 **Kivai 生成的媒体文件**（视频或配音）。
#[tauri::command]
pub async fn open_media(state: State<'_, AppState>, path: String) -> Result<()> {
    const ALLOWED_EXT: [&str; 6] = ["mp4", "webm", "mov", "m4v", "mp3", "wav"];
    let real = checked_media_path(&state, &path, &ALLOWED_EXT)?;

    // ShellExecuteW 在文件关联没设好/系统忙的时候可能卡一会儿，放到阻塞线程上，
    // 别把异步运行时占住（和 `open_output` 同一条纪律）。
    tokio::task::spawn_blocking(move || crate::deep::tools::opener::shell_open(&real))
        .await
        .map_err(|e| KivaiError::Msg(format!("打开媒体文件失败：{e}")))?
        .map_err(KivaiError::Msg)
}

/// 在资源管理器里定位一个 **Kivai 生成的媒体文件**（视频 / 配音 / 图片），并选中它。
#[tauri::command]
pub async fn reveal_media(state: State<'_, AppState>, path: String) -> Result<()> {
    const ALLOWED_EXT: [&str; 12] = [
        "mp4", "webm", "mov", "m4v", "mp3", "wav", "png", "jpg", "jpeg", "webp", "gif", "bmp",
    ];
    // 文件被删或改名时单独给一句明确的原因（界面会把它显示成居中气泡）。
    if !std::path::Path::new(&path).exists() {
        return Err(KivaiError::Msg(
            "这个文件已不在原来的位置（可能被删除或改名）。".into(),
        ));
    }
    let real = checked_media_path(&state, &path, &ALLOWED_EXT)?;
    tokio::task::spawn_blocking(move || crate::deep::commands::reveal(&real))
        .await
        .map_err(|e| KivaiError::Msg(format!("定位媒体文件失败：{e}")))?
}

/// 在资源管理器里定位一个**登记过的产出**（工具调用行上的定位图标用）。
///
/// 行为和 `reveal_media` 一样：文件不在了给同一条提示；差别只在路径校验——
/// 产出可以是任意文件类型或目录，不能套媒体扩展名白名单，改成要求它确实记在
/// 产出表（或媒体索引）里。和 `reveal_media` 一样，前端传来的路径不可信，
/// 这里重新 canonicalize 并核对登记记录。
#[tauri::command]
pub async fn reveal_output_path(state: State<'_, AppState>, path: String) -> Result<()> {
    if !std::path::Path::new(&path).exists() {
        return Err(KivaiError::Msg(
            "这个文件已不在原来的位置（可能被删除或改名）。".into(),
        ));
    }
    let real = std::path::Path::new(&path).canonicalize().map_err(|_| {
        KivaiError::Msg("这个文件已不在原来的位置（可能被删除或改名）。".into())
    })?;
    // canonicalize 的结果在 Windows 上带 `\\?\` 前缀，登记时的 path_key 两种形状
    // 都可能有，所以原始字符串和真实路径各查一遍（和 checked_media_path 同口径）。
    let recorded = state.with_db(|conn| {
        Ok(
            db::is_recorded_media_path(conn, &crate::deep::output::key_of(&real))?
                || db::is_recorded_media_path(
                    conn,
                    &crate::deep::output::key_of(std::path::Path::new(&path)),
                )?,
        )
    })?;
    if !recorded {
        return Err(KivaiError::Msg("只能定位 Kivai 登记过的产出。".into()));
    }
    tokio::task::spawn_blocking(move || crate::deep::commands::reveal(&real))
        .await
        .map_err(|e| KivaiError::Msg(format!("定位文件失败：{e}")))?
}

/// 消息卡片上的「另存为」：弹系统保存框，把生成好的媒体复制到用户选的位置。
///
/// 目标位置**由后端弹框、用户当场选**，不接受前端传路径：这样命令本身没有
/// 「往任意位置写文件」的能力，webview 里任何一段 JS 都绕不过弹框。源文件仍走
/// `checked_media_path`（媒体根 / 已登记产出 / 扩展名白名单）。
///
/// 只复制不移动。保存框已经问过用户「是否替换」，确认了就直接覆盖；但拒绝把
/// 文件另存到它自己头上（那会截断源文件）。返回最终路径；用户取消返回 `None`。
#[tauri::command]
pub async fn save_media_copy(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<Option<String>> {
    const ALLOWED_EXT: [&str; 6] = ["mp4", "webm", "mov", "m4v", "mp3", "wav"];
    let real = checked_media_path(&state, &path, &ALLOWED_EXT)?;
    let file_name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "媒体文件".into());
    let ext = real
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let picked = app
        .dialog()
        .file()
        .set_title("另存为")
        .set_file_name(file_name)
        .add_filter("媒体文件", &[ext.as_str()])
        .blocking_save_file();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let dest = picked
        .into_path()
        .map_err(|_| KivaiError::Msg("这个保存位置不能用，换一个地方试试。".into()))?;

    // 保存框允许用户输入原始路径。真存到自己头上会先截断源文件，必须挡住。
    // Windows 上路径大小写不敏感，按小写比较；canonicalize 同时解开符号链接。
    let same_file = dest
        .canonicalize()
        .map(|d| {
            d.to_string_lossy().to_lowercase() == real.to_string_lossy().to_lowercase()
        })
        .unwrap_or(false);
    if same_file {
        return Err(KivaiError::Msg(
            "不能把视频另存到它原来的位置，换个文件名或文件夹吧。".into(),
        ));
    }
    tokio::fs::copy(&real, &dest)
        .await
        .map_err(|e| KivaiError::Msg(format!("另存为失败：{e}")))?;
    Ok(Some(dest.to_string_lossy().into_owned()))
}

/// 启动时 / 改媒体目录后，把媒体根放进 asset 协议的运行时 scope。
///
/// asset 协议自带 Range，`<video>` 才能拖进度条；但它的 scope 初始为空。
/// 这里**只**放行 Kivai 的媒体根，用户指定目录里的产出在 `media_video_path`
/// 里按具体文件放行。不要图省事写 `**`——那等于把整台机器暴露给前端。
pub(crate) fn allow_media_root(app: &AppHandle, root: &std::path::Path) {
    let _ = std::fs::create_dir_all(root);
    if let Err(e) = app.asset_protocol_scope().allow_directory(root, true) {
        eprintln!("[media] 放行媒体目录失败：{e}");
    }
}

/// 给聊天里的 `<video>` 用的本地视频路径。
///
/// 前端拿到路径后走 `convertFileSrc` 转成 asset 协议地址。校验和
/// `open_media` 共用 `checked_media_path`（媒体根 / 已登记产出 / 扩展名），
/// 再把**这一个文件**加进 asset 协议的运行时 scope；媒体根之外的产出也能播。
#[tauri::command]
pub async fn media_video_path(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<String> {
    const ALLOWED_EXT: [&str; 4] = ["mp4", "webm", "mov", "m4v"];
    let real = checked_media_path(&state, &path, &ALLOWED_EXT)?;
    app.asset_protocol_scope()
        .allow_file(&real)
        .map_err(|e| KivaiError::Msg(format!("视频预览通道没放行：{e}")))?;
    Ok(real.to_string_lossy().into_owned())
}

/// 把一段**配音产物**读成 data URL，给聊天里的 `<audio>` 内嵌播放用。
///
/// 和 `open_media` 共用同一份 `media_root` 边界校验——这条命令绝不能变成
/// 「读任意文件」的入口。只接受音频扩展名；超过 32 MB 就让用户用默认程序打开
/// （data URL 会把整段音频塞进 IPC 消息，太大既慢又占内存）。
#[tauri::command]
pub async fn media_audio_data(state: State<'_, AppState>, path: String) -> Result<String> {
    const ALLOWED_EXT: [&str; 2] = ["mp3", "wav"];
    const MAX_BYTES: u64 = 32 * 1024 * 1024;

    let real = checked_media_path(&state, &path, &ALLOWED_EXT)?;
    let len = tokio::fs::metadata(&real)
        .await
        .map_err(|_| KivaiError::Msg("这个音频文件已经不在原来的位置了。".into()))?
        .len();
    if len > MAX_BYTES {
        return Err(KivaiError::Msg(format!(
            "音频有 {}，超过 {} 不能内嵌播放；请用「用默认程序打开」播放。",
            crate::tools::human_size(len),
            crate::tools::human_size(MAX_BYTES)
        )));
    }
    let bytes = tokio::fs::read(&real)
        .await
        .map_err(|e| KivaiError::Msg(format!("读取音频失败：{e}")))?;

    let ext = real
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => return Err(KivaiError::Msg("这个文件类型不是音频。".into())),
    };
    let b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        &bytes,
    );
    Ok(format!("data:{mime};base64,{b64}"))
}

/// 中断**这条会话**正在进行的生成（Esc / 停止按钮）。
///
/// 并行时别的会话还在跑，所以必须带 id。只是翻一个取消令牌，真正的停止发生在
/// `chat_stream` 的读取循环里——它每收到一个 chunk 就检查一次。所以中断的粒度
/// 是一个 chunk 之内。
#[tauri::command]
pub async fn abort_generation(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<()> {
    state.abort_generation(&session_id);
    Ok(())
}

// ─────────────────────────── 记忆 ───────────────────────────

/// 面板要看的记忆：**只有日常那一层**。
///
/// 长期记忆（`Tier::Deep`，做梦沉淀出来的那层）用户 2026-10-16 明确要求隐藏：
/// 「只给开关，内容不给用户看，用户自然也不能在界面上进行删除修改」。
/// 所以这个命令只回日常层，不是「回全部、让前端自己过滤」——前端过滤是能绕过的，
/// 而且那样长期记忆的内容照样会发到 WebView 里。
///
/// 注入用的那份（`turn::prepare` 里的 `memory::recall_deep` + 日常层）**照旧两层**：
/// 那是另一条路，那边要的就是两层都参与（开关关着时由
/// `memory::long_term_is_live` 把深度那一段整段拿掉）。
/// 面板要的一行记忆：原来那条记忆的字段原样拍平，再加两个存在性标记。
///
/// 拍平是为了不让前端改一套形状——记忆本身还是 `Memory`，只是多了
/// `sourceSessionExists` / `sourceMessageExists` 两个只读标记。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelMemory {
    #[serde(flatten)]
    memory: Memory,
    source_session_exists: bool,
    source_message_exists: bool,
}

#[tauri::command]
pub async fn list_memories(state: State<'_, AppState>) -> Result<Vec<PanelMemory>> {
    state.with_db(|conn| {
        Ok(db::list_daily_memory_rows(conn)?
            .into_iter()
            .map(|r| PanelMemory {
                memory: r.memory,
                source_session_exists: r.session_exists,
                source_message_exists: r.message_exists,
            })
            .collect())
    })
}

/// 面板上改一条记忆。只对日常层有效。
///
/// 改完会顺手排一次做梦：`manual_edit_at` 是紧急触发条件，不等攒够 30 条。
/// 深度开关关着时 `spawn_if_enabled` 自己会走开，标记留在库里等打开再处理。
#[tauri::command]
pub async fn update_memory(state: State<'_, AppState>, id: String, content: String) -> Result<()> {
    let content = content.trim().to_string();
    if content.is_empty() {
        return fail("记忆内容不能为空。要删就直接删。");
    }
    let len = content.chars().count();
    let max = crate::deep::dream::MAX_MEMORY_CHARS;
    if len > max {
        return fail(format!(
            "这条太长了：深度记忆一条最多 {max} 个字符，现在 {len} 个。删减后再保存。"
        ));
    }
    state.with_db(|conn| {
        if db::update_memory(conn, &id, &content)? == 0 {
            return Err(daily_write_refused(conn, &id, "改"));
        }
        Ok(())
    })?;
    crate::deep::dream::spawn_if_enabled(state.db.clone(), state.http.clone());
    Ok(())
}

/// 面板上删一条记忆。只对日常层有效。
///
/// 已经晋升过的行按用户看到的意思办：连它在深度层里的条目一起硬删——**前提是
/// 深度AI 总开关和做梦开关都开着**。任一关着时深度层处于封存/停更状态，这里
/// 只删日常行，不去动深度层，也不排队等以后再删。
#[tauri::command]
pub async fn delete_memory(state: State<'_, AppState>, id: String) -> Result<()> {
    state.with_db(|conn| {
        if delete_daily_with_linked_deep(conn, &id)? == 0 {
            return Err(daily_write_refused(conn, &id, "删"));
        }
        Ok(())
    })
}

/// 面板上批量删日常记忆。长期记忆和正在等深度处理的行一条都碰不到
/// （逐条走 `db::delete_memory` 的判定）。返回实际删掉的条数：选中的条目可能
/// 在确认这一小会儿里被做梦晋升走了，那几条会被跳过，界面随后重读列表。
///
/// 晋升过的行和单条删除同一条规则：两个深度开关都开着时，连深度条目一起删。
#[tauri::command]
pub async fn delete_daily_memories(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<usize> {
    state.with_db(|conn| {
        let mut n = 0;
        for id in &ids {
            n += delete_daily_with_linked_deep(conn, id)?;
        }
        Ok(n)
    })
}

/// 删一条日常行；如果它已经进过深度层、而且深度这一侧是开着的，把链接到的
/// 深度条目也硬删。
///
/// 「字面做法」是用户 2026-12-04 定的：用户看到的就是「删了它 = 它没了」，
/// 哪怕那条深度条目还被别的日常行共享。关着开关时不动深度层——那是封存态，
/// 不做「排队等打开再删」这种复杂路径。
fn delete_daily_with_linked_deep(conn: &Connection, id: &str) -> Result<usize> {
    let row = db::get_memory(conn, id)?;
    let follow_deep = row.as_ref().is_some_and(|m| {
        m.tier == Tier::Daily
            && m.promoted_at.is_some()
            && crate::deep::enabled(conn)
            && crate::deep::settings::dreaming_enabled(conn)
    });
    // 先把链接读出来：`db::delete_memory` 会把 `daily_id` 这一侧的边清掉。
    let linked: Vec<String> = if follow_deep {
        db::linked_deep_sources(conn, id)?
            .into_iter()
            .map(|(deep_id, _)| deep_id)
            .collect()
    } else {
        Vec::new()
    };
    let n = db::delete_memory(conn, id)?;
    if n > 0 && !linked.is_empty() {
        db::delete_memories(conn, &linked)?;
    }
    Ok(n)
}

/// 面板上的一次改动**一行都没落上**，那到底是哪种「没落上」。
///
/// 两种可能，用户能做的事完全不同，所以说的话必须不一样：
///
/// - 这条现在是**长期记忆**了（做梦刚把它晋升走）：面板不给改也不给删。
///   说清这一点，用户才不会以为「点了没反应是自己点错了」。
/// - 这条**真的不在了**（被做梦晋升后清理、或被另一处删掉）：让他刷新。
///
/// SQL 那边已经用 `WHERE tier = 'daily'` 把长期行挡住了（`db::update_memory` 有
/// 为什么不能「先查后改」的说明），这里只负责**把零行解释成人话**。
fn daily_write_refused(conn: &Connection, id: &str, verb: &str) -> KivaiError {
    // 带标记的行已经从面板隐藏，正常路径点不到；这里兜住旧界面或别的调用方
    // 拿旧 id 来改/删的情况，不能把「正在等深度处理」说成「不在了」。
    if matches!(db::memory_mark(conn, id), Ok(Some(_))) {
        return KivaiError::Msg(format!(
            "这条正在等待写进深度记忆，面板上不能{verb}。它不在列表里，等深度流程处理完即可。"
        ));
    }
    match db::memory_tier(conn, id) {
        Ok(Some(Tier::Deep)) => KivaiError::Msg(format!(
            "这条已经沉淀成长期记忆了，面板上不能{verb}。深度记忆不直接改；\
             要改内容，请改面板里对应的日常记忆，下次整理时会同步进深度层。\
             关掉深度AI 的话它会整层封存，不再参与对话。"
        )),
        _ => KivaiError::Msg("这条记忆已经不在了，刷新一下看看。".into()),
    }
}

/// 取上次整理的结果，供记忆面板显示一句交代
#[tauri::command]
pub async fn memory_digest(state: State<'_, AppState>) -> Result<Option<MemoryDigest>> {
    state.with_db(db::load_digest)
}

/// 取上次日常记忆清理的结果，顺带检查一次「该不该清」。
///
/// 检查本身在启动时也会跑一次（见 `memory::spawn_daily_cleanup`）；放在这里是因为
/// 用户切到弱 7 天档位之后，可能一天都不会重启——打开记忆面板那一下顺手看一眼，
/// 新档位才能及时生效。仍然没有「现在清一次」的按钮：要不要清由档位和时间算，
/// 不由手滑决定。
#[tauri::command]
pub async fn cleanup_digest(state: State<'_, AppState>) -> Result<Option<CleanupDigest>> {
    state.with_db(|conn| {
        let _ = memory::cleanup_daily_if_due(conn);
        memory::last_cleanup(conn)
    })
}

/// 日常记忆保留几档：7 / 15 / 60 天。面板上的分段控件读它。
#[tauri::command]
pub async fn get_daily_retention(state: State<'_, AppState>) -> Result<i64> {
    state.with_db(memory::daily_retention_days)
}

/// 改保留档位。只接受 7 / 15 / 60，其他值直接拒（避免界面传错一个数
/// 就把清理窗口改成 0 天）。
#[tauri::command]
pub async fn set_daily_retention(state: State<'_, AppState>, days: i64) -> Result<i64> {
    state.with_db(|conn| memory::set_daily_retention_days(conn, days))
}

// 这里原来有个 `organize_memories` 命令，就是记忆面板上那个「立即整理」按钮。
// 2026-10-16 用户要求连按钮一起删掉，理由是：整理**每轮对话结束都会自动跑一次**
// （见 `send_message` 的收尾和 `deep::commands::send_message_deep`），手动那条
// 除了「不等下一轮、现在就跑一次」没有多出任何能力。留着的害处是有一次实测出来的
// ——用户以为「必须点它记忆才会进去」，实际上那条记忆是自动那次写的，点击只是把
// 面板的列表重读了一遍，于是「手动整理」这条命令一直在替自动那条背锅。
//
// 没有它就少了一条**同步**触发整理的路径，这是有意的：整理要模型、要等几秒，
// 而结果本来就会写进 digest，面板上那行「上次整理」照样显示。

// ─────────────────────────── 记忆整理（内部） ───────────────────────────

/// 一次完整的整理：读历史 → 提炼 → 去重 → 入库 → 记录结果。
///
/// 只有一个调用者：[`spawn_organize`]（每轮对话结束时由 `send_message` 和
/// `deep::commands::send_message_deep` 各自调一次）。
async fn organize_once(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    session_id: &str,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    injected_deep: &[Memory],
) -> Result<MemoryDigest> {
    let lock = || {
        db.lock()
            .map_err(|_| KivaiError::Msg("数据库锁被破坏了".into()))
    };

    // 只整理**游标之后**的新消息。原来每轮都看「最近 12 条」，同一个窗口会在
    // 下一轮被整段再抽一遍——模型把已经记过的事重新复述成候选，只是换个说法，
    // 库里就多一条；窗口里还有旧轮次的上下文，抽出来的「经历」也常是旧闻。
    // 游标存的是最后一条已整理的消息，清理/删除会话时一起清掉（见 `db`）。
    let (
        transcript,
        context,
        known_before,
        tainted,
        anchor,
        allow_deep_ops,
        batch_last,
        project_info,
    ) = {
        let conn = lock()?;
        // 项目记忆只跟着**真项目**走。未分组会话读到 `None`，模型也就看不见
        // 项目列表、写不了项目记忆。
        let project_info = db::session_project_info(&conn, session_id)?;
        let cursor = db::get_organize_cursor(&conn, session_id)?;
        // 只读游标之后的增量。以前每轮把整个会话连同图片/附件读出来，长会话会
        // 越来越慢；现在按 `(created_at, rowid)` 在 SQL 里定位。
        let pending = db::list_messages_after(&conn, session_id, cursor.as_deref())?;
        // 一次送不完整段增量：从旧到新按整轮收，最多 8000 字。剩下的留在
        // 游标之后，下一轮（或下一次整理）继续，不会因为一次截断而丢失。
        let take = memory::delta_batch(&pending);
        let batch = &pending[..take];

        // 记忆面板要能跳回「它是什么时候被记住的」。模型抽的是这一批对话，
        // 说不出是哪一条，所以取**这一批里最后一条用户消息**当锚点——用户点
        // 「跳到来源消息」想看到的通常是自己说的那句，而不是紧跟着的 AI 回复；
        // 没有用户消息才退回最后一条（比如只有工具结果的会话）。
        let anchor = batch
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .or_else(|| batch.last())
            .map(|m| m.id.clone());

        // 增量从 user 消息开始，「就按这个改」这类话的指代对象在游标之前。带上
        // 最近一两条只当上下文，提示词里明确要求不要从中提炼。
        let context = match cursor.as_deref() {
            Some(cursor) if !batch.is_empty() => {
                let before =
                    db::list_messages_before(&conn, session_id, cursor, memory::CONTEXT_MAX_MESSAGES)?;
                memory::format_context(&before, memory::CONTEXT_MAX_CHARS)
            }
            _ => String::new(),
        };

        // 「工具在这个会话里碰过什么」——**整个会话**，不是这一批的窗口。
        //
        // 窗口不够用是实测出来的：那条路径是 `05:33` 真列目录时进来的，而带着它的
        // 记忆是 10 小时之后（`15:49`）才抽出来的，那时候窗口里只剩几串**没有轨迹**的
        // 抄件。所以要在整个会话里收，而不能只看「这一轮最近聊了什么」。
        //
        // 收的时机也必须是**入库前**：这一列（`Memory::from_tools`）只在插入那一下
        // 能定，之后再想补就得靠猜。
        //
        // 只取「助手 + 确实用过工具」的那几行，不再为这一列读整段历史。
        let touches = db::list_tool_touches(&conn, session_id)?;
        let tainted = memory::tool_touched_tokens_of(touches.iter().map(|(content, tools)| {
            ("assistant", content.as_str(), Some(tools.as_slice()))
        }));

        // 给模型的「已经记住的」列表**只拿日常那一层**。两个理由都是硬的：
        //
        // ① 长期记忆是封存的。这份列表会拼进提示词**发出去**，带上深层就等于
        //    「开关关着、长期记忆照样发给服务商」——这是「封存」最容易被漏掉的一条路：
        //    内容出境的路上没有任何界面能让人看见。
        // ② 去重和 `bump_memory_hit` 也走这份列表。命中一条**深度**记忆的话，
        //    用户刚说的新事实会被判成「已经记过了」，于是**不进日常层**——
        //    而深层在界面上看不见，用户看到的是自己刚说的话凭空消失了。
        //    跨层去重走单独的 embedding 判重，见下面的 `filter_deep_duplicates`。
        (
            memory::format_transcript(batch),
            context,
            db::list_recent_daily(&conn, memory::DAILY_KNOWN_WINDOW)?,
            tainted,
            anchor,
            // 深度侧两个开关都开着，才把深度层交给模型删改。总开关关着是封存；
            // 做梦关着时长期记忆只读——fact / chunk 的 update / delete / dedupe
            // 一律不收，也不写标记排队（用户 2026-12-04 把「修改」纳入了做梦的范围）。
            // add 不受这条影响：它只落日常层，等做梦打开后再晋升。
            memory::long_term_is_live(&conn)
                && crate::deep::settings::dreaming_enabled(&conn),
            batch.last().map(|m| m.id.clone()),
            project_info,
        )
    };

    if transcript.trim().is_empty() {
        // 没有游标之后的新消息。正常流程里每轮结束都会产生新消息，走到这里
        // 说明上一趟已经整理到末尾了（比如同一轮被触发了两次）。不推进游标，
        // 也不触发做梦。
        //
        // **不覆盖已有的 digest**：重复触发时，面板刚显示的「记住 N 条」会被
        // 一句「没有新的消息要整理」顶掉，看起来像那一轮白干了。只有从来没有
        // 任何 digest 时才写这条。
        let digest = MemoryDigest {
            added: 0,
            corrected: 0,
            at: db::now_ms(),
            error: None,
            note: Some("这段对话没有新的消息要整理：上次整理已经覆盖到这里。".into()),
        };
        let conn = lock()?;
        if db::load_digest(&conn)?.is_none() {
            db::save_digest(&conn, &digest)?;
        }
        return Ok(digest);
    }

    // 项目记忆清单在**锁外**读：它是磁盘文件，不该占着数据库锁。
    // 读出来的顺序就是 P1、P2……；后面落地时用的还是这同一份，快照才对得上。
    let project_context = project_info.as_ref().map(|info| {
        let entries = crate::project_memory::entries_for_extract(std::path::Path::new(&info.root));
        memory::ProjectContext {
            name: info.name.clone(),
            entries: entries
                .into_iter()
                .map(|e| memory::ProjectKnown {
                    id: e.id,
                    text: e.text,
                })
                .collect(),
        }
    });

    // HTTP 期间不持锁
    let outcome = memory::extract_candidates_scoped(
        http,
        protocol,
        base_url,
        api_key,
        model,
        &transcript,
        &context,
        &known_before,
        injected_deep,
        allow_deep_ops,
        project_context.as_ref(),
    )
    .await;

    // 入库之前先做两道「不落库的判重」，都在开库锁之前：
    // ① 同一轮内部：模型在 none 里写一遍，又换个说法在 add/update 里写一遍；
    // ② 跨层：这条内容已经作为深度记忆存在（或这一轮已经注入给它看过）。
    // 两道都只是「不收」，不改已有数据；判重失败一律放行（见 helper 的说明）。
    let mut skipped_same_round = 0usize;
    let mut skipped_deep = 0usize;
    let outcome = match outcome {
        Ok(mut got) => {
            // 带标记的操作代表用户明确的意图（记下/更正），正文优先；同一件事
            // 在 none 里又出现就丢掉——两份进两层只会让注入内容重复。
            // 只拿 general 的操作来挡普通候选：项目记忆是另一层，同一句话在
            // 项目里记过，不代表用户的全局日常里也该消失。
            let mut marked: Vec<&str> = got
                .marked
                .iter()
                .filter(|o| {
                    o.scope == memory::MemoryScope::General
                        && o.mark != crate::domain::MemoryMark::Delete
                })
                .map(|o| o.text.as_str())
                .collect();
            // 新事实现在也先落日常层，和普通经历一样要挡同一轮里的复述。
            marked.extend(got.fact_candidates.iter().map(|f| f.text.as_str()));
            let mut kept: Vec<String> = Vec::new();
            for c in std::mem::take(&mut got.candidates) {
                // 带标记的那条代表用户明确的意图，正文优先；但两条普通候选之间
                // 不能像以前那样直接丢掉后一条——模型常把同一件事先写短、再写
                // 完整（「阈值改成 0.93」→「…并重跑了测试」），丢后一条会丢细节。
                // 和落库路径一样用 `merge_text` 合并。
                if marked.iter().any(|m| memory::text_duplicate(&c, m)) {
                    skipped_same_round += 1;
                    continue;
                }
                if let Some(pos) = kept
                    .iter()
                    .position(|k| memory::text_duplicate(&c, k))
                {
                    let merged = crate::deep::dream::merge_text(
                        &kept[pos],
                        &c,
                        memory::DAILY_MERGE_MAX_CHARS,
                    );
                    if merged != kept[pos] {
                        kept[pos] = merged;
                    }
                    skipped_same_round += 1;
                    continue;
                }
                kept.push(c);
            }
            got.candidates = kept;

            if allow_deep_ops {
                skipped_deep =
                    filter_deep_duplicates(db, http, &mut got.candidates, injected_deep).await;
            }
            Ok(got)
        }
        Err(e) => Err(e),
    };

    // 带深度操作标记的日常行数。要在 flush 之后才能决定摘要里怎么说：
    // 做梦开着时由 flush 的实际结果交代，关着时只能说明「已收下，等打开再处理」。
    let mut marked_added = 0usize;
    let mut digest = match outcome {
        Err(e) => {
            // 同一批连续失败到顶就跳过。失败原因多半是永久的（模型上下文太小、
            // 400、鉴权错误），一直卡在这里会让游标之后的记忆永远不更新；宁可
            // 丢掉这一段，也要让后面的消息继续走。瞬时错误不会碰到上限。
            let mut note = None;
            if let Some(last) = batch_last.as_deref() {
                let fails = bump_organize_failure(session_id, last);
                if fails >= ORGANIZE_MAX_FAILS {
                    let conn = lock()?;
                    db::set_organize_cursor(&conn, session_id, last)?;
                    clear_organize_failure();
                    note = Some(format!(
                        "这段对话连续 {fails} 次没整理成（最后一次错误：{e}），已跳过这段；\
                         后面的消息会继续整理。"
                    ));
                }
            }
            MemoryDigest {
                added: 0,
                corrected: 0,
                at: db::now_ms(),
                error: Some(e.to_string()),
                note,
            }
        }
        Ok(mut got) => {
            // 先把项目操作从通用操作里摘出去：它们写项目文件，不进日常层，
            // 也不进深度层的 flush。
            let project_ops: Vec<memory::MarkedOp> = got
                .marked
                .iter()
                .filter(|o| o.scope == memory::MemoryScope::Project)
                .cloned()
                .collect();
            got.marked
                .retain(|o| o.scope == memory::MemoryScope::General);

            let mut project_notes: Vec<String> = Vec::new();
            if let Some(info) = project_info.as_ref() {
                // 模型调用要几秒；这几秒里项目可能改了目录、被删了，或者会话被
                // 移到了别的项目。写之前再确认一次：旧项目的记忆不能落进新项目，
                // 已经删掉的文件也不该被重新建回来。
                let current = {
                    let conn = lock()?;
                    db::session_project_info(&conn, session_id)?
                };
                let still_same = current
                    .as_ref()
                    .is_some_and(|cur| cur.id == info.id && cur.root == info.root);
                if still_same {
                    let root = std::path::Path::new(&info.root);
                    if got.clear_project {
                        if crate::project_memory::clear_entries(root) {
                            project_notes.push("项目记忆已按你的要求清空。".into());
                        } else {
                            project_notes.push(
                                "你要求清空项目记忆，但记忆文件没能删掉（可能被占用或没有权限）。"
                                    .into(),
                            );
                        }
                    }

                    let mut writes = Vec::new();
                    for text in std::mem::take(&mut got.project_candidates) {
                        writes.push(crate::project_memory::ProjectWrite::Add {
                            text,
                            kind: crate::project_memory::ProjectEntryKind::Experience,
                            session_id: Some(session_id.to_string()),
                        });
                    }
                    for op in project_ops {
                        let target = op.target_id.clone();
                        let snapshot = op.target_snapshot.clone();
                        let write = match op.mark {
                            crate::domain::MemoryMark::Add => {
                                crate::project_memory::ProjectWrite::Add {
                                    text: op.text,
                                    kind: crate::project_memory::ProjectEntryKind::Fact,
                                    session_id: Some(session_id.to_string()),
                                }
                            }
                            crate::domain::MemoryMark::Update => match (target, snapshot) {
                                (Some(id), Some(snapshot)) => {
                                    crate::project_memory::ProjectWrite::Update {
                                        id,
                                        snapshot,
                                        text: op.text,
                                    }
                                }
                                _ => continue,
                            },
                            crate::domain::MemoryMark::Delete => match (target, snapshot) {
                                (Some(id), Some(snapshot)) => {
                                    crate::project_memory::ProjectWrite::Delete { id, snapshot }
                                }
                                _ => continue,
                            },
                            crate::domain::MemoryMark::Dedupe => match (target, snapshot) {
                                (Some(id), Some(snapshot)) => {
                                    crate::project_memory::ProjectWrite::Dedupe {
                                        id,
                                        snapshot,
                                        text: op.text,
                                    }
                                }
                                _ => continue,
                            },
                            // 项目记忆没有 chunk/fact 之分，解析层也不会给项目操作
                            // 打 promote；这只是让 match 保持穷尽。
                            crate::domain::MemoryMark::Promote => continue,
                        };
                        writes.push(write);
                    }

                    let summary = crate::project_memory::apply_writes(root, &writes);
                    let changed = summary.added
                        + summary.updated
                        + summary.deleted
                        + summary.merged;
                    if changed > 0 {
                        let mut parts = Vec::new();
                        if summary.added > 0 {
                            parts.push(format!("新增 {}", summary.added));
                        }
                        if summary.updated > 0 {
                            parts.push(format!("更新 {}", summary.updated));
                        }
                        if summary.merged > 0 {
                            parts.push(format!("合并 {}", summary.merged));
                        }
                        if summary.deleted > 0 {
                            parts.push(format!("删除 {}", summary.deleted));
                        }
                        project_notes.push(format!("项目记忆已更新：{}。", parts.join("、")));
                    }
                    if summary.missed > 0 {
                        project_notes.push(format!(
                            "有 {} 条项目记忆操作没找到目标（整理期间可能被改过或删掉了），\
                             没有生效。",
                            summary.missed
                        ));
                    }
                    if !summary.persisted {
                        project_notes.push(
                            "项目记忆这次没能写到磁盘（目录不可写或被占用），改动没保存。"
                                .into(),
                        );
                    }
                } else {
                    let skipped =
                        got.project_candidates.len() + project_ops.len() + got.clear_project as usize;
                    got.project_candidates.clear();
                    if skipped > 0 {
                        project_notes.push(format!(
                            "整理期间这个会话的项目被换掉或解绑了，这一轮的 {skipped} 条\
                             项目记忆没有写入（避免写到别的项目里）。"
                        ));
                    }
                }
            } else {
                // 未绑定项目的会话：解析时已经按 `dropped_project_scope` 计数丢掉，
                // 这里只需要确保不会漏进通用层。
                got.project_candidates.clear();
            }

            let conn = lock()?;
            // 列表**重新读一遍**，不用上面那份快照（问题在 `known_before` 的名字里：
            // 它是「发请求之前」的）。模型调用要几秒，这几秒里做梦可能把某条晋升走了、
            // 清理可能删了几条——更正靠逐字命中，拿旧快照匹配就会去改一条已经不是
            // 日常行的记忆（`correct_memory` 会返回 0 行，白跑一趟）。
            let mut known = db::list_recent_daily(&conn, memory::DAILY_KNOWN_WINDOW)?;
            let mut added = 0usize;
            for c in got.candidates {
                // 空候选直接扔。`parse_candidates` 已经过滤过一遍，这里是第二道
                // ——它下面那条路走到「不重复」就会插库，而插一条空的记忆是
                // 用户永远删不干净的（界面上它是个没法点选的气泡）。
                if c.trim().is_empty() {
                    continue;
                }
                // 命中不是「丢掉」，是「这条又被提到了」——给那条记忆的计数 +1；
                // 候选正文更完整时还要并进去（见下面）。
                //
                // 这个计数是梦境的**确定性信号**：一条被反复提到的事实（「主力语言是
                // Rust」）会攒出高 `hits`，于是够格晋升进深度记忆。原来这里是一句
                // `continue`，那个信号就白扔了——而它不用新写一套统计，是白捡的。
                //
                // 顺带刷新 `updated_at`（在 `bump_memory_hit` / `merge_daily_content`
                // 里做），月度清理靠它判「最近还有人提」——见那一列上的说明。
                if let Some(m) = memory::find_duplicate(&c, &known) {
                    let id = m.id.clone();
                    let old = m.content.clone();
                    // 命中不是「丢掉」：日常层也是一个服务深度层的中间层，这里
                    // 和深度层一样把更完整的正文并进旧行。否则「用户叫小杰」
                    // 先入库后，更完整的「用户叫小杰，做后端」只会让旧行 +1，
                    // 「做后端」这半句就永远没了。
                    let merged = crate::deep::dream::merge_text(
                        &old,
                        &c,
                        memory::DAILY_MERGE_MAX_CHARS,
                    );
                    if merged != old {
                        db::merge_daily_content(&conn, &id, &merged, Some(session_id))?;
                        // 同一轮后面的候选要跟合并后的正文比较，不能还用旧快照。
                        if let Some(slot) = known.iter_mut().find(|k| k.id == id) {
                            slot.content = merged;
                        }
                    } else {
                        db::bump_memory_hit(&conn, &id, Some(session_id))?;
                    }
                    continue;
                }
                let m = db::insert_memory(
                    &conn,
                    &c,
                    Some(session_id),
                    Tier::Daily,
                    memory::mentions_tool_tokens(&c, &tainted),
                )?;
                // 锚点记的是「记住它的时候」，不是「第一次出现它的时候」——
                // 抽取窗口里没法再精确定位到句子，这个是最接近且不会撒谎的答案。
                db::set_memory_source_message(&conn, &m.id, anchor.as_deref())?;
                known.push(m);
                added += 1;
            }

            // 模型标成新事实的 general `add`：落成 `kind = fact` 的普通日常行，
            // 和经历一样在面板上可见、可改；做梦按 `kind` 把它沉淀成深度 fact。
            //
            // 去重只在**同 kind** 的行里找。一句事实若被并进 chunk，90 天后可能
            // 被遗忘；反过来经历也不该被事实吃掉。两条各自走各自的管道。
            for f in got.fact_candidates {
                if f.text.trim().is_empty() {
                    continue;
                }
                let dup = memory::find_duplicate_kind(
                    &f.text,
                    &known,
                    crate::domain::MemoryKind::Fact,
                )
                .map(|m| (m.id.clone(), m.content.clone()));
                if let Some((id, old)) = dup {
                    let merged = crate::deep::dream::merge_text(
                        &old,
                        &f.text,
                        memory::DAILY_MERGE_MAX_CHARS,
                    );
                    if merged != old {
                        db::merge_daily_content(&conn, &id, &merged, Some(session_id))?;
                        if let Some(slot) = known.iter_mut().find(|k| k.id == id) {
                            slot.content = merged;
                        }
                    } else {
                        db::bump_memory_hit(&conn, &id, Some(session_id))?;
                    }
                    continue;
                }
                let m = db::insert_daily_fact(
                    &conn,
                    &f.text,
                    Some(session_id),
                    memory::mentions_tool_tokens(&f.text, &tainted),
                    &f.related,
                )?;
                db::set_memory_source_message(&conn, &m.id, anchor.as_deref())?;
                known.push(m);
                added += 1;
            }

            // 带深度操作标记的日常行。它们**不参与**普通日常那套去重（`known` 里
            // 没有它们），否则一句「用户要求记下的新事实」会被判成「已经记过了」
            // 而被吞掉。标记和正文在同一个 INSERT 里落库：分两步写的话，中间崩一次
            // 就会留下一条没有操作、却存着「删除/更新」语义的日常记忆。
            for op in got.marked {
                let m = db::insert_marked_daily(
                    &conn,
                    &op.text,
                    Some(session_id),
                    memory::mentions_tool_tokens(&op.text, &tainted),
                    op.mark,
                    op.target_id.as_deref(),
                    op.target_snapshot.as_deref(),
                    op.fact_target_id
                        .as_deref()
                        .zip(op.fact_target_snapshot.as_deref()),
                    &op.related,
                )?;
                // 和普通候选同一个锚点：面板上「跳到来源」要落在这一轮的用户消息上。
                db::set_memory_source_message(&conn, &m.id, anchor.as_deref())?;
                marked_added += 1;
            }

            // 更正**放在新增后面**，顺序是有讲究的：这一轮模型如果既把新事实照旧
            // 说了一遍（进了 add）、又把它更正了，先跑新增的话那句旧原文会被判成
            // 「重复」而不入库；反过来先跑更正，那句旧原文就成了「没记过的新事实」，
            // 会被重新插一条——用户刚纠正完，旧说法又回来了。
            let (corrected, missed) =
                apply_corrections(&conn, &mut known, got.corrections, &tainted)?;

            // 这一批落完才推进游标。落库中途失败（`?` 提前返回）时不推进：
            // 下一轮会把同一批再抽一遍，重复的候选靠 `find_duplicate` 挡住，
            // 不会丢；反过来先推进再失败，这批消息就永远不会再被看到了。
            //
            // 模型输出抠不出 JSON（`unparsable`）也推进：那批消息已经"看过"了，
            // 卡着不动只会让游标永久停在一条坏消息后面，后面每轮都重抽同一段。
            // 这类失败已经由下面 note 里那句交代出来。
            if let Some(last) = batch_last.as_deref() {
                db::set_organize_cursor(&conn, session_id, last)?;
            }
            clear_organize_failure();

            MemoryDigest {
                added,
                corrected,
                at: db::now_ms(),
                error: None,
                // 两件「非正常路径」的交代合在一句里（见 `MemoryDigest::note`）。
                // 这是「它怎么什么都没记住」和「这段对话确实没什么可记的」之间
                // 唯一的分界，所以宁肯啰嗦也不能静默。
                //
                // 更正**不在这里留样本**（和清理那边不一样，那边删了就真没了）：
                // 更正改的就是面板上那条，改完什么样用户一眼能看到，改错了也能直接
                // 编辑改回来。真正会让人困惑的只有「一条更正没落地」，所以只说这个。
                note: {
                    let mut parts = Vec::new();
                    // 最坏的那种先说：**一条都没读成**。它和「没什么可记的」在数据上
                    // 分不开（都是 added=0、error=null），所以必须在文字上分开。
                    if got.unparsable {
                        parts.push(
                            "模型这次的输出里没能解析出 JSON（既不是对象也不是数组），\
                             所以一条都没读到。这不是「这段对话没什么可记的」，\
                             是它没按格式交——多半换个小模型就好，也可能服务商改了返回格式。"
                                .to_string(),
                        );
                    }
                    if got.dropped_overlong > 0 {
                        parts.push(format!(
                            "有 {} 条候选因为太长（超过 {} 字）或者为空被丢掉，没有入库。\
                             那多半是模型在写小作文、不是事实；但说一声，\
                             免得你以后对着「怎么没记住」猜。",
                            got.dropped_overlong,
                            memory::MAX_CANDIDATE_CHARS
                        ));
                    }
                    if skipped_same_round + skipped_deep > 0 {
                        parts.push(format!(
                            "有 {} 条候选没有重复入库：它们和同一轮里的其他条目重复，\
                             或者已经作为深度记忆存在。",
                            skipped_same_round + skipped_deep
                        ));
                    }
                    if got.copied_examples > 0 {
                        parts.push(format!(
                            "拦下 {} 条和提示词里的格式示例一模一样的条目——那是模型没的\
                             可提炼时照抄示例交差，不是用户说过的事。",
                            got.copied_examples
                        ));
                    }
                    if missed > 0 {
                        parts.push(format!(
                            "有 {missed} 条更正没能落地：模型引的原文对不上任何一条记忆，\
                             所以一个字都没改。"
                        ));
                    }
                    if got.dropped_ops > 0 {
                        parts.push(format!(
                            "有 {} 条深度记忆操作没生效：深度AI 或做梦关着、\
                             目标不在这一轮注入的清单里、正文太长，或者格式不合格，\
                             整条被丢掉了。",
                            got.dropped_ops
                        ));
                    }
                    if got.dropped_relations > 0 {
                        parts.push(format!(
                            "有 {} 条关联没建上：编号不在这一轮注入的清单里、指回了自己、\
                             重复或者超过每条操作的额度。主操作不受影响。",
                            got.dropped_relations
                        ));
                    }
                    if got.dropped_project_scope > 0 {
                        parts.push(format!(
                            "有 {} 条项目记忆没有写入：当前会话没有绑定项目，项目记忆\
                             无处可存，也不能塞进通用记忆。",
                            got.dropped_project_scope
                        ));
                    }
                    if got.dropped_project_ops > 0 {
                        parts.push(format!(
                            "有 {} 条项目记忆操作没生效：目标不在这一轮的项目记忆清单里、\
                             正文太长或者格式不合格，整条被丢掉了。",
                            got.dropped_project_ops
                        ));
                    }
                    parts.extend(project_notes);
                    (!parts.is_empty()).then(|| parts.join(" "))
                },
            }
        }
    };

    // 深度操作被允许（总开关和做梦都开着）时冲一次深度层；上一轮临时失败的也
    // 在这里重试。做梦关着时这一轮根本不会收标记，已有的旧标记原样留着，打开
    // 做梦后由 `catch_up_after_enable` 接上。必须在拿库锁之前调用——flush
    // 内部要多次开锁、还要算向量。
    let mut flush_reported = false;
    if allow_deep_ops {
        match crate::deep::flush::flush_marks(db, http).await {
            Ok(summary) => {
                if let Some(note) = summary.note() {
                    flush_reported = true;
                    digest.note = Some(match digest.note.take() {
                        Some(prev) => format!("{prev} {note}"),
                        None => note,
                    });
                }
            }
            Err(e) => {
                // 标记还在，下一轮会再试。这一刻没有第二个地方能说，只能写进 digest。
                flush_reported = true;
                let note = format!("深度记忆操作这次没能处理：{e}。标记还留着，下次整理会重试。");
                digest.note = Some(match digest.note.take() {
                    Some(prev) => format!("{prev} {note}"),
                    None => note,
                });
            }
        }
    }

    // 标记收下了不等于已经写进深度层。flush 没给出任何结果时（做梦关着、或另一趟
    // 还在处理）这里补一句实话，不能再让用户以为「立刻」生效了。
    if marked_added > 0 {
        let dreaming = {
            let conn = lock()?;
            crate::deep::settings::dreaming_enabled(&conn)
        };
        let note = if !dreaming {
            format!("另有 {marked_added} 条深度操作已收下；做梦当前关着，打开后处理。")
        } else if !flush_reported {
            format!("另有 {marked_added} 条深度操作已收下，交给深度流程处理。")
        } else {
            String::new()
        };
        if !note.is_empty() {
            digest.note = Some(match digest.note.take() {
                Some(prev) => format!("{prev} {note}"),
                None => note,
            });
        }
    }

    {
        let conn = lock()?;
        db::save_digest(&conn, &digest)?;
    }
    Ok(digest)
}

/// 把这一轮还留着的普通候选和深度层比一遍，返回跳过条数。
///
/// 比的对象是**所有 active fact + 这一轮注入清单**（后者可能含 chunk）。判据是
/// embedding 余弦 ≥ [`crate::embedding::cos_thresholds`] 的合并档（内置模型
/// 0.90，其它模型 0.93），和梦境 ETL 合并用的是同一份阈值。之前这里写死 0.93，
/// 内置模型下会放过一批 ETL 之后还要合并的重复行。
///
/// ## 为什么不扫全量 chunk
/// 候选和某条 chunk 讲的是同一件事时，梦境 ETL 会在同一阈值上再合一次——这里再扫
/// 一遍全量 chunk，只是多花一次向量和一次相似度计算，不改变结果。fact 不一样：
/// fact 不参与 ETL 合并，不在这里挡住就会在深度层和日常层各存一份。
///
/// ## 开关关着时整段跳过
/// 深度层封存，embedding 是**出境请求**；而且这一轮模型根本没看见深度清单，
/// 「已经知道」的判断也无从谈起。
///
/// ## 任何失败都放行，但会记一笔并退避
/// 没配 embedding、请求失败、某条目标没有当前模型的向量（换过 embedding 模型）
/// ——这些情况一律**不判重**。多收一条日常行的代价，比把用户刚说的话丢掉小得多。
/// 但失败原因要写进 `embedding::LAST_ERROR_KEY`，并且 5 分钟内不再重试：每次
/// 整理都去撞同一个坏掉的接入点，只会把每轮对话拖慢，还刷一屏日志。
async fn filter_deep_duplicates(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    candidates: &mut Vec<String>,
    injected: &[Memory],
) -> usize {
    if candidates.is_empty() {
        return 0;
    }
    // 刚失败过就整段跳过，连库都不用开。
    if db::now_ms() < DEDUPE_BACKOFF_UNTIL.load(Ordering::Relaxed) {
        return 0;
    }
    let (rt, merge_cos, targets, vectors) = {
        let Ok(conn) = db.lock() else { return 0 };
        let Some(rt) = crate::embedding::resolve(&conn).ok().flatten() else {
            return 0;
        };
        let merge_cos = crate::embedding::cos_thresholds(&rt.model_key()).1;
        let mut targets = match db::list_active_facts(&conn) {
            Ok(v) => v,
            Err(e) => {
                record_dedupe_failure(&conn, &format!("读深度事实失败，这次跳过跨层判重：{e}"));
                return 0;
            }
        };
        for m in injected {
            if !targets.iter().any(|t| t.id == m.id) {
                targets.push(m.clone());
            }
        }
        if targets.is_empty() {
            return 0;
        }
        let ids: Vec<String> = targets.iter().map(|m| m.id.clone()).collect();
        let vectors = match db::vectors_for_ids(&conn, &rt.model_key(), &ids) {
            Ok(v) => v.into_iter().collect::<std::collections::HashMap<_, _>>(),
            Err(e) => {
                record_dedupe_failure(&conn, &format!("读深度向量失败，这次跳过跨层判重：{e}"));
                return 0;
            }
        };
        (rt, merge_cos, targets, vectors)
    };
    // 到这里已经放开库锁：embedding 是网络请求，绝不跨 `.await` 持锁。
    let embedded = match crate::embedding::embed_batch(http, &rt, candidates.as_slice()).await {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("候选算向量失败，这次跳过跨层判重：{e}");
            // 锁可能正被别人占着；记不上就算了，退避时间照设。
            match db.lock() {
                Ok(conn) => record_dedupe_failure(&conn, &msg),
                Err(_) => {
                    DEDUPE_BACKOFF_UNTIL
                        .store(db::now_ms() + DEDUPE_BACKOFF_MS, Ordering::Relaxed);
                    eprintln!("[记忆] {msg}");
                }
            }
            return 0;
        }
    };

    let mut kept = Vec::with_capacity(candidates.len());
    let mut skipped = 0usize;
    for (text, vec) in std::mem::take(candidates).into_iter().zip(embedded) {
        let duplicated = targets.iter().any(|t| {
            vectors
                .get(&t.id)
                .map_or(false, |v| crate::embedding::cosine(&vec, v) >= merge_cos)
        });
        if duplicated {
            skipped += 1;
        } else {
            kept.push(text);
        }
    }
    *candidates = kept;
    skipped
}

/// 把模型交的更正落进库里：`(落了几条, 有几条没落地)`。
///
/// ## 为什么从 `organize_once` 里拆出来
/// 这里的判断值得单独测，而且**「对不上」有两种完全不同的原因**：
///
/// ① **之前已经落地了**。用户可能在后面的对话里把同一句更正再说一遍，而那时
///    `old` 那句原文已经不存在了（已经被改掉了）；同一批里模型也可能把同一条
///    更正交两遍。这是正常情况，
///    算成「没落地」的话，面板上会永久挂着一句「有 N 条更正没落地」，用户会以为
///    记忆一直没改对——而这句警告从此再也不会消失。
/// ② 模型引错了原文（抄歪、或者编了一条根本不存在的）。这个**必须说出来**：
///    用户明明纠正过，记忆却一个字没变，界面上不能一片安静。
///
/// 判据是**严格命中**（`find_exact`，不是包含匹配）：`new` 那句已经在库里了，
/// 就算落地过了。模型换了个说法的话这里认不出来，会记成②——宁可多报一句，
/// 也不能把真问题咽下去。
///
/// ## 为什么不是「删掉旧的、插一条新的」
/// 见 `db::correct_memory`：`hits` / `source_sessions` 得保住，那是 ETL 判断
/// 「值不值得沉淀」的证据，而**被用户亲口确认过的记忆恰恰最该被沉淀下去**。
///
/// `tainted` 是这一趟会话里「工具碰过的东西」（`memory::tool_touched_tokens`），
/// 用来给改完的内容重判一次来源：新说法里提到了工作目录里的东西，那它照样是
/// **从工作目录里来的**（那一列只增不减，见 `db::correct_memory`）。
fn apply_corrections(
    conn: &Connection,
    known: &mut Vec<Memory>,
    corrections: Vec<(String, String)>,
    tainted: &std::collections::BTreeSet<String>,
) -> Result<(usize, usize)> {
    let mut corrected = 0usize;
    let mut missed = 0usize;

    for (old, new) in corrections {
        let Some(id) = memory::find_exact(&old, known).map(|m| m.id.clone()) else {
            if memory::find_exact(&new, known).is_none() {
                missed += 1;
            }
            continue;
        };
        // 改完的内容也过一遍来源判据（见 `db::correct_memory`：那一列是**或**上去的
        // ——用户把一条记忆编辑得更笼统了，它也还是从工作目录里来的）。
        if db::correct_memory(conn, &id, &new, memory::mentions_tool_tokens(&new, tainted))? == 0 {
            // 极小的一条缝：锁拿到手之后、写库之前它被做梦晋升走了
            // （`correct_memory` 的 `WHERE` 卡着层）。不动它，照实记一句。
            missed += 1;
            continue;
        }
        corrected += 1;
        // 本地那份也跟着改：这一轮后面还有别的判断（比如 digest 的措辞），
        // 而且下一轮抽取要的是改完之后的列表。
        if let Some(slot) = known.iter_mut().find(|k| k.id == id) {
            slot.from_tools |= memory::mentions_tool_tokens(&new, tainted);
            slot.content = new;
            slot.corrected = true;
        }
    }

    Ok((corrected, missed))
}

/// 这一轮**跳过整理**时，把原因写进 digest。
///
/// 三个跳过条件（被中断、这一轮出错、认出编造的工具痕迹）原来都只是让
/// `if` 不成立就走开，库里那份 digest 停在上一轮：面板上继续写着「上次整理 ·
/// 新增 0 条」，而这一轮压根没跑。这两件事在界面上长得一模一样——用户没法判断
/// 「是没什么可记的」还是「这一轮根本没轮到整理」。
///
/// 写在 digest 里而不弹窗：整理是后台任务，跳过不等于出错，不该打断对话。
/// 也不打日志就完事：用户不会去翻日志，而他会翻记忆面板。
pub(crate) fn record_organize_skipped(db: &Arc<Mutex<Connection>>, why: &str) {
    let Ok(conn) = db.lock() else { return };
    let digest = MemoryDigest {
        // 这一轮没有新增、也没有更正——写 0 是**实话**，不是没数据。
        added: 0,
        corrected: 0,
        at: db::now_ms(),
        error: None,
        note: Some(format!(
            "这一轮没有整理记忆：{why}。\
             下一轮会把这几条消息一起看进去，不会漏。"
        )),
    };
    // 存不下来只能走日志：这份东西**就是**交代本身，而此刻没有第二个地方能说。
    // 失败也不许悄悄咽掉——那会让「面板上那句还是上一轮的」变成无解的现象。
    if let Err(e) = db::save_digest(&conn, &digest) {
        eprintln!("[记忆整理] 跳过原因写不进 digest：{e}");
    }
}

/// 整理轮次串行化：上一轮还在抽/落库时，下一轮排队等它跑完。
///
/// 原来每轮直接 spawn，两轮重叠时各自基于旧的 `known` 快照去重，同一条候选可能
/// 被插两遍。串行化之后第二轮会在第一轮落库之后重新读列表，`find_duplicate`
/// 能看见刚插进去的那条。用 tokio 的异步锁而不是原子标志：这里等的是几秒的
/// HTTP，不能把执行线程堵住。
static ORGANIZE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 抽取连续失败几次就跳过当前这批（2026-11-19）。
///
/// 游标只在成功时推进，遇到一个**永远失败**的批次（模型上下文太小、400、鉴权
/// 错误）时，之后每一轮都会重试同一批，新消息永远排在它后面，记忆从此停更。
/// 计数只活在进程内：重启后最多再试 [`ORGANIZE_MAX_FAILS`] 次，不需要落库。
const ORGANIZE_MAX_FAILS: u32 = 3;
static ORGANIZE_FAILS: Mutex<Option<(String, String, u32)>> = Mutex::new(None);

/// 记录一次失败，返回同一批连续失败了几次。
fn bump_organize_failure(session_id: &str, batch_last: &str) -> u32 {
    let mut slot = ORGANIZE_FAILS.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_mut() {
        Some((s, b, n)) if s == session_id && b == batch_last => {
            *n += 1;
            *n
        }
        _ => {
            *slot = Some((session_id.to_string(), batch_last.to_string(), 1));
            1
        }
    }
}

fn clear_organize_failure() {
    *ORGANIZE_FAILS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 跨层判重失败后的冷却。embedding 失败多半是配置/网络问题，每轮重试既没用又
/// 刷日志；冷却期间直接放行（判重本来就是 fail-open）。
const DEDUPE_BACKOFF_MS: i64 = 5 * 60 * 1000;
static DEDUPE_BACKOFF_UNTIL: AtomicI64 = AtomicI64::new(0);

fn record_dedupe_failure(conn: &Connection, msg: &str) {
    // 写进 `last_embedding_error`，设置页的状态行原本就会读它。
    let _ = db::set_meta(conn, crate::embedding::LAST_ERROR_KEY, msg);
    DEDUPE_BACKOFF_UNTIL.store(db::now_ms() + DEDUPE_BACKOFF_MS, Ordering::Relaxed);
    eprintln!("[记忆] {msg}");
}

/// 后台异步跑整理。失败不打扰用户，只把结果写进 digest，等用户看记忆面板时自己发现。
///
/// 这是「失败要可见」的实现方式：不弹窗、不打断，但**绝不静默**。
///
/// `pub(crate)` 是给 `deep::commands::send_message_deep` 用的：深度AI 那一轮聊完
/// 也要整理记忆，而且**必须是同一份**——各写一遍的话，「整理出来的东西不一样」
/// 这种事要等到用户发现记忆面板的内容变味了才查得出来，那时候已经很难倒推了。
///
/// 做梦放在 `organize_once` 返回之后触发：整理里包含 `flush_marks`，梦境的素材
/// 和队列状态都要等这一步写完才稳定。原来在调用方紧接着 spawn，实际和整理并发，
/// 注释里的「排在整理后面」并不成立。
pub(crate) fn spawn_organize(
    db: Arc<Mutex<Connection>>,
    http: reqwest::Client,
    session_id: String,
    protocol: Protocol,
    base_url: String,
    api_key: String,
    model: String,
    injected_deep: Vec<Memory>,
) {
    tauri::async_runtime::spawn(async move {
        let _guard = ORGANIZE_LOCK.lock().await;
        // 错误已经写进 digest（面板看得见），这里再打一行日志：不然「连续 3 次
        // 失败就跳过这段」的机制亮不亮过，事后连日志都查不出来。
        if let Err(e) = organize_once(
            &db,
            &http,
            &session_id,
            protocol,
            &base_url,
            turn::opt_key(&api_key),
            &model,
            &injected_deep,
        )
        .await
        {
            eprintln!("[记忆整理] {e}");
        }
        // 整理（含 flush）已经落完，再把梦境任务排进队列。它自己有 DreamGuard
        // 单飞，和下一轮整理不会同时改深度层（深度写还有 `DEEP_WRITE` 互斥）。
        crate::deep::dream::spawn_if_enabled(db, http);
    });
}

// ─────────────────────────── 其他 ───────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub db_path: String,
    pub version: String,
    /// Tauri 的版本。关于对话框里展示，前端的 `getTauriVersion()` 也能拿到，
    /// 但启动时已经取了这一份，没必要再多一条 IPC。
    pub tauri_version: String,
    /// 系统名和架构（`windows` / `x86_64`）。同样只给关于对话框看。
    pub os: String,
    pub arch: String,
}

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> Result<AppInfo> {
    Ok(AppInfo {
        db_path: state.db_path.to_string_lossy().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        tauri_version: tauri::VERSION.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// 一个临时库文件。用完自己删（含 WAL 的两个伴生文件）。
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("kivai-cmdtest-{tag}-{}.db", db::new_id()));
            Self(p)
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn temp_db(tag: &str) -> (TempDb, Connection) {
        let tmp = TempDb::new(tag);
        let conn = db::open(&tmp.0).expect("建临时库");
        (tmp, conn)
    }

    /// 缓存命中的那一轮：没有正文、没有轨迹，错误只留服务商原话。
    #[test]
    fn a_cached_failure_keeps_the_vendor_message() {
        let raw = "发起对话失败：https://api.example.com/v1/chat/completions 返回 HTTP 400。\n该模型不支持对话。";
        let t = BasicTurn::cached_failure(raw.to_string());
        assert!(t.text.is_empty());
        assert!(t.stats.is_none());
        assert!(t.traces.is_empty());
        let err = t.error.expect("必须有错误");
        assert_eq!(err, raw, "报错只留服务商原话：{err}");
    }

    /// **跳过整理也要留下一份交代。**
    ///
    /// 这条钉的是 2026-10-19 排查出来的那个洞：三个跳过条件原来让 `if` 直接不成立
    /// 就走开，digest 停在上一轮，面板上照样显示「新增 0 条」。而用户看到的
    /// 「它怎么什么都没记住」和「这一轮根本没整理」是同一句话。
    #[test]
    fn a_skipped_round_still_leaves_a_digest() {
        let (_tmp, conn) = temp_db("skip-digest");
        let db = std::sync::Arc::new(std::sync::Mutex::new(conn));

        record_organize_skipped(&db, "这一轮被你中断了");

        let d = db::load_digest(&db.lock().unwrap())
            .expect("读得回来")
            .expect("必须留下一份");
        assert_eq!((d.added, d.corrected), (0, 0), "没整理就是 0，不许编");
        assert!(d.error.is_none(), "跳过不是出错");
        let note = d.note.expect("要说清为什么");
        assert!(note.contains("没有整理"), "{note}");
        assert!(note.contains("中断"), "原因要原样带上：{note}");
        assert!(note.contains("下一轮"), "还得说清不会漏：{note}");
    }

    /// 面板删一条已晋升的日常行：两个深度开关都开着时，按链接**字面硬删**
    /// 深度条目（哪怕它还被别的日常行共享）；指向这条日常的链接一并清掉。
    #[test]
    fn deleting_a_promoted_daily_row_follows_links_into_the_deep_layer() {
        let (_tmp, conn) = temp_db("delete-follow");
        crate::deep::settings::set_enabled(&conn, true).unwrap();
        crate::deep::settings::set_dreaming_enabled(&conn, true).unwrap();
        let deep = db::insert_deep_memory(
            &conn,
            "用户养了一只猫",
            crate::domain::MemoryKind::Fact,
            None,
            1,
            false,
        )
        .unwrap();
        let daily = db::insert_daily_fact(&conn, "用户养了一只猫", None, false, &[]).unwrap();
        let other = db::insert_memory(&conn, "另一条日常", None, Tier::Daily, false).unwrap();
        db::insert_memory_link(&conn, &deep.id, &daily.id, "用户养了一只猫").unwrap();
        db::insert_memory_link(&conn, &deep.id, &other.id, "另一条日常").unwrap();
        db::mark_daily_promoted(
            &conn,
            &[(daily.id.clone(), "用户养了一只猫".into())],
            db::now_ms(),
        )
        .unwrap();

        assert_eq!(delete_daily_with_linked_deep(&conn, &daily.id).unwrap(), 1);
        assert!(db::get_memory(&conn, &daily.id).unwrap().is_none());
        assert!(
            db::get_memory(&conn, &deep.id).unwrap().is_none(),
            "用户看到的「删了它 = 它没了」，共享的深度条目也删"
        );
        assert!(
            db::get_memory(&conn, &other.id).unwrap().is_some(),
            "别的日常行不受影响"
        );
        let links: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memory_links WHERE daily_id = ?1",
                rusqlite::params![daily.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(links, 0, "指向被删日常行的链接要清掉");
    }

    /// 任一深度开关关着就是封存/停更态：只删日常行，不动深度层，也不排队。
    #[test]
    fn deleting_a_promoted_row_with_either_switch_off_only_touches_daily() {
        for (deep_on, dreaming_on) in [(true, false), (false, true)] {
            let (_tmp, conn) = temp_db("delete-sealed");
            crate::deep::settings::set_enabled(&conn, deep_on).unwrap();
            crate::deep::settings::set_dreaming_enabled(&conn, dreaming_on).unwrap();
            let deep = db::insert_deep_memory(
                &conn,
                "用户养了一只猫",
                crate::domain::MemoryKind::Fact,
                None,
                1,
                false,
            )
            .unwrap();
            let daily = db::insert_daily_fact(&conn, "用户养了一只猫", None, false, &[]).unwrap();
            db::insert_memory_link(&conn, &deep.id, &daily.id, "用户养了一只猫").unwrap();
            db::mark_daily_promoted(
                &conn,
                &[(daily.id.clone(), "用户养了一只猫".into())],
                db::now_ms(),
            )
            .unwrap();

            assert_eq!(delete_daily_with_linked_deep(&conn, &daily.id).unwrap(), 1);
            assert!(db::get_memory(&conn, &daily.id).unwrap().is_none());
            assert!(
                db::get_memory(&conn, &deep.id).unwrap().is_some(),
                "开关关着（deep={deep_on}, dreaming={dreaming_on}）时深度层是封存态"
            );
        }
    }

    /// 还没晋升的行（`promoted_at IS NULL`）就算有历史链接，也不往深度层找。
    #[test]
    fn deleting_an_unpromoted_daily_row_never_touches_the_deep_layer() {
        let (_tmp, conn) = temp_db("delete-unpromoted");
        crate::deep::settings::set_enabled(&conn, true).unwrap();
        crate::deep::settings::set_dreaming_enabled(&conn, true).unwrap();
        let deep = db::insert_deep_memory(
            &conn,
            "用户养了一只猫",
            crate::domain::MemoryKind::Fact,
            None,
            1,
            false,
        )
        .unwrap();
        let daily = db::insert_daily_fact(&conn, "用户养了一只猫", None, false, &[]).unwrap();
        db::insert_memory_link(&conn, &deep.id, &daily.id, "用户养了一只猫").unwrap();

        assert_eq!(delete_daily_with_linked_deep(&conn, &daily.id).unwrap(), 1);
        assert!(
            db::get_memory(&conn, &deep.id).unwrap().is_some(),
            "没进过深度层的行不需要去深度层里找"
        );
    }

    /// 「工具在这个会话里碰过什么」——**空的**。
    ///
    /// 大多数更正测试和工具无关，用这一份就够；来源标记本身另有测试（见
    /// [`a_correction_that_mentions_a_tool_path_is_marked_as_tool_derived`]）。
    fn no_tools() -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::new()
    }

    /// **改完的内容提到了工具碰过的东西 → 它照样是从工作目录里来的。**
    ///
    /// 这一列只在插入那一下能定（见 `Memory::from_tools`），更正这条路得自己再判一次，
    /// 不然「用户把那条改成了含路径的说法」会绕开这一列——而它唯一的作用就是关着深度AI
    /// 时把这条封存。
    ///
    /// 顺带钉住**只增不减**：原来不是工具来的，改完之后是了 → 变成 1；反过来
    /// （原来就是、改完不提了）**不许**变回 0。
    #[test]
    fn a_correction_that_mentions_a_tool_path_is_marked_as_tool_derived() {
        let (_tmp, conn) = temp_db("correct-tools");
        let dir = r"C:\Users\demo\AppData\Local\Temp\Kivai 测试目录";
        db::insert_memory(&conn, "用户用 Windows", None, Tier::Daily, false).unwrap();

        // 这一趟会话里「工具碰过」的东西：那条真列表里出现过的路径。
        let mut tainted = no_tools();
        tainted.insert(dir.to_string());

        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        let (corrected, _) = apply_corrections(
            &conn,
            &mut known,
            vec![(
                "用户用 Windows".into(),
                format!("用户的工作目录是 {dir}"),
            )],
            &tainted,
        )
        .unwrap();
        assert_eq!(corrected, 1);

        let after = &db::list_memories_by_tier(&conn, Tier::Daily).unwrap()[0];
        assert!(after.from_tools, "提到了工具碰过的路径，就该记下来源");
        assert!(known[0].from_tools, "本地那份镜像也得跟上");

        // 再改回去：来源是**来源**，不因为内容变干净就消失
        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        apply_corrections(
            &conn,
            &mut known,
            vec![(
                format!("用户的工作目录是 {dir}"),
                "用户喜欢把项目放在临时目录里".into(),
            )],
            &no_tools(),
        )
        .unwrap();
        assert!(
            db::list_memories_by_tier(&conn, Tier::Daily).unwrap()[0].from_tools,
            "改干净了也还是从那儿来的——这一列只增不减"
        );
    }

    /// **用户当场纠正 → 原地改掉那条记忆，并打上标记。**
    ///
    /// 这是用户 2026-10-16 那条补充要求的落地处：「如果在对话中给了用户错误的记忆
    /// 信息，用户也说了，要即时更新进记忆里面」。所以它测的是三件事：内容真的改了、
    /// `corrected` 真的打上了（注入那边靠它压过长期层，见 `memory::pick`）、
    /// id 和两个计数**没被重置**（删了重插会归零，而这两个是 ETL 的证据信号）。
    #[test]
    fn a_correction_rewrites_the_row_in_place() {
        let (_tmp, conn) = temp_db("correct");
        let m = db::insert_memory(&conn, "用户用 Windows", None, Tier::Daily, false).unwrap();
        conn.execute(
            "UPDATE memories SET hits = 3, source_sessions = 2 WHERE id = ?1",
            rusqlite::params![m.id],
        )
        .unwrap();

        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        let (corrected, missed) = apply_corrections(
            &conn,
            &mut known,
            vec![("用户用 Windows".into(), "用户现在用 Linux".into())],
            &no_tools(),
        )
        .unwrap();

        assert_eq!((corrected, missed), (1, 0));

        let after = &db::list_memories_by_tier(&conn, Tier::Daily).unwrap()[0];
        assert_eq!(after.content, "用户现在用 Linux");
        assert!(after.corrected, "要打标记：注入时靠它压过长期层里那条旧的");
        assert_eq!(after.id, m.id, "同一条，不是删了重插");
        assert_eq!((after.hits, after.source_sessions), (3, 2), "计数不许归零");
        assert!(after.updated_at >= m.updated_at, "改过就该刷新时间");

        // 本地那份也跟着改了，不然这一轮后面的判断会拿着旧内容
        assert_eq!(known[0].content, "用户现在用 Linux");
        assert!(known[0].corrected);
    }

    /// 标点和空白不算差别：模型抄回来的原文常常多一个句号。
    #[test]
    fn a_correction_matches_across_punctuation() {
        let (_tmp, conn) = temp_db("correct-punct");
        db::insert_memory(&conn, "用户用 Windows", None, Tier::Daily, false).unwrap();
        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();

        let (corrected, missed) = apply_corrections(
            &conn,
            &mut known,
            vec![("  用户用 Windows。 ".into(), "用户现在用 Linux".into())],
            &no_tools(),
        )
        .unwrap();

        assert_eq!((corrected, missed), (1, 0));
        assert_eq!(
            db::list_memories_by_tier(&conn, Tier::Daily).unwrap()[0].content,
            "用户现在用 Linux"
        );
    }

    /// **同一条更正会被连着好几轮重复交上来**，所以落地之后的那几轮必须**安静**。
    ///
    /// 落地之后 `old` 那句就不存在了，如果不管这个，面板上会永久挂着一句
    /// 「有 N 条更正没落地」——用户会以为记忆一直没改对，而这句警告再也不会消失。
    #[test]
    fn a_correction_that_already_landed_is_not_reported_as_missed() {
        let (_tmp, conn) = temp_db("correct-twice");
        db::insert_memory(&conn, "用户用 Windows", None, Tier::Daily, false).unwrap();

        // 第一轮：真改
        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        let pair = vec![("用户用 Windows".into(), "用户现在用 Linux".into())];
        assert_eq!(apply_corrections(&conn, &mut known, pair.clone(), &no_tools()).unwrap(), (1, 0));

        // 第二轮：模型把同一件事又说了一遍（对话窗口里还留着那句纠正）
        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        assert_eq!(
            apply_corrections(&conn, &mut known, pair, &no_tools()).unwrap(),
            (0, 0),
            "重复交上来的同一条更正不该报成「没落地」"
        );
    }

    /// 引错了原文就是**什么都没改**，而这件事必须被数出来（进 digest 的 note）。
    ///
    /// 「对不上就不动」是这一层唯一的安全保障（模型爱顺手润色要引用的句子），
    /// 但它有个代价：用户的更正会静默失效。所以「静默」在这里必须被计数抵消掉。
    #[test]
    fn an_unmatched_correction_changes_nothing_and_is_counted() {
        let (_tmp, conn) = temp_db("correct-miss");
        db::insert_memory(&conn, "用户用 Windows", None, Tier::Daily, false).unwrap();
        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();

        let (corrected, missed) = apply_corrections(
            &conn,
            &mut known,
            vec![
                // 原文被润色过，对不上
                ("该用户使用 Windows 系统".into(), "用户现在用 Linux".into()),
                // 干脆是编的
                ("用户最喜欢 Python".into(), "用户最喜欢 Go".into()),
            ],
            &no_tools(),
        )
        .unwrap();

        assert_eq!((corrected, missed), (0, 2));
        let after = &db::list_memories_by_tier(&conn, Tier::Daily).unwrap()[0];
        assert_eq!(after.content, "用户用 Windows", "一个字都不许动");
        assert!(!after.corrected);
    }

    /// 一条更正只改**一条**：原文能对上好几条（包含匹配会那样）也不许多改。
    /// 用的是相等匹配（`find_exact`），所以这里钉住的是「别为了多改几条放宽它」。
    #[test]
    fn a_correction_touches_exactly_one_row() {
        let (_tmp, conn) = temp_db("correct-one");
        db::insert_memory(&conn, "用户用 Windows", None, Tier::Daily, false).unwrap();
        db::insert_memory(&conn, "用户用 Windows 写后端", None, Tier::Daily, false).unwrap();
        let mut known = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();

        let (corrected, _missed) = apply_corrections(
            &conn,
            &mut known,
            vec![("用户用 Windows".into(), "用户现在用 Linux".into())],
            &no_tools(),
        )
        .unwrap();
        assert_eq!(corrected, 1);

        let all = db::list_memories_by_tier(&conn, Tier::Daily).unwrap();
        let changed = all.iter().filter(|m| m.corrected).count();
        assert_eq!(changed, 1, "只许改动逐字对上的那一条：{all:?}");
        assert!(
            all.iter().any(|m| m.content == "用户用 Windows 写后端"),
            "近似的那条不许被顺手改掉"
        );
    }

    use crate::agent::SummarySink;

    /// 带独立数据目录的临时 AppState（工具结果文件按 data_dir 落盘）。
    struct TempState {
        dir: std::path::PathBuf,
        state: Option<AppState>,
    }

    impl TempState {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-cmdstate-{tag}-{}",
                db::new_id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let state = AppState::new(dir.join("test.db")).expect("建临时 state");
            Self {
                dir,
                state: Some(state),
            }
        }
        fn state(&self) -> &AppState {
            self.state.as_ref().unwrap()
        }
        fn finish(mut self) {
            drop(self.state.take());
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Drop for TempState {
        fn drop(&mut self) {
            drop(self.state.take());
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn summary_sink_persists_validated_cursor_and_rejects_bad_ones() {
        let ts = TempState::new("summary-sink");
        let (sid, u) = ts
            .state()
            .with_db(|conn| {
                let s = db::create_session(conn, None, None, None)?;
                let u = db::append_message(conn, &s.id, "user", "开始", None, None, None)?;
                db::ensure_tool_turn(conn, &s.id, &u.id, "t1")?;
                Ok((s.id, u.id))
            })
            .unwrap();
        let sink = SessionSummarySink::new(ts.state(), &sid);
        let reads = ts.state().read_state(&sid);
        let key = "e:/proj/src/a.rs";
        reads.record(key, 9, 1, None, "fn main() {}");
        assert!(reads.unchanged(key, 9, 1, None));
        assert_eq!(ts.state().note_compress_failure(&sid), 1);
        assert_eq!(ts.state().note_compress_failure(&sid), 2);
        let persist = |summary: &str, upto: &str, seq: Option<i64>| crate::agent::SummaryPersist {
            summary: summary.to_string(),
            upto_message_id: upto.to_string(),
            upto_tool_round_seq: seq,
            source: "auto",
        };

        let first = sink.save_summary(persist("第一份", &u, Some(0))).unwrap();
        assert_eq!(first.anchor_message_id, u);
        assert_eq!(first.anchor_tool_round_seq, Some(0));
        assert_eq!(first.source, "auto");
        assert_eq!(first.covered_count, 1);
        let stored = ts
            .state()
            .with_db(|conn| db::get_session_summary(conn, &sid))
            .unwrap()
            .unwrap();
        assert_eq!(stored.summary, "第一份");
        assert_eq!(stored.upto_tool_round_seq, Some(0));
        assert_eq!(ts.state().compress_failures(&sid), 0, "成功落库清连续失败计数");
        assert!(
            !reads.unchanged(key, 9, 1, None),
            "摘要换了，读文件去重先整体标失效"
        );

        // 游标超出工具链轮次 / 水位线消息不存在：拒绝，旧摘要和边界原样保留。
        assert!(sink.save_summary(persist("越界", &u, Some(1))).is_none());
        assert!(sink.save_summary(persist("没锚点", "missing", None)).is_none());
        let stored = ts
            .state()
            .with_db(|conn| db::get_session_summary(conn, &sid))
            .unwrap()
            .unwrap();
        assert_eq!(stored.summary, "第一份");
        assert_eq!(stored.upto_tool_round_seq, Some(0));

        // 不带游标的摘要（普通持久压缩）照常写。
        reads.record(key, 9, 1, None, "fn main() {}");
        assert!(reads.unchanged(key, 9, 1, None));
        ts.state().note_compress_failure(&sid);
        let second = sink.save_summary(persist("整轮摘要", &u, None)).unwrap();
        assert_eq!(second.anchor_tool_round_seq, None);
        assert_eq!(second.summary, "整轮摘要");
        let boundaries = ts
            .state()
            .with_db(|conn| db::list_session_compactions(conn, &sid))
            .unwrap();
        assert_eq!(boundaries.len(), 2, "失败的不留边界，成功的两次各一条");
        assert_eq!(boundaries[0].summary, "第一份");
        assert_eq!(boundaries[1].summary, "整轮摘要");
        assert_eq!(boundaries[1].source, "auto");
        let stored = ts
            .state()
            .with_db(|conn| db::get_session_summary(conn, &sid))
            .unwrap()
            .unwrap();
        assert_eq!(stored.summary, "整轮摘要");
        assert_eq!(stored.upto_tool_round_seq, None);
        assert_eq!(ts.state().compress_failures(&sid), 0);
        assert!(!reads.unchanged(key, 9, 1, None));

        ts.finish();
    }

    #[test]
    fn tool_output_resolution_covers_file_inline_evicted_and_ui_rows() {
        let ts = TempState::new("tool-output");
        let state = ts.state();
        let sid = state
            .with_db(|conn| Ok(db::create_session(conn, None, None, None)?.id))
            .unwrap();
        let data_dir = state.data_dir();
        // 原始文件 90 万字节，界面展开只读前 256KB 并标截断。
        let big = "文".repeat(300_000);
        let (rel_file, raw, original, truncated) =
            crate::tools::archive::write_result_file(&data_dir, &sid, "ar_t1_0_0", &big)
                .unwrap();
        assert!(!truncated);

        let (assistant_id, inline_rel) = state
            .with_db(|conn| {
                let u = db::append_message(conn, &sid, "user", "读文件", None, None, None)?;
                db::ensure_tool_turn(conn, &sid, &u.id, "t1")?;
                let make = |id: &str, archive: &str, result: &str, chars: usize| {
                    crate::tool_replay::ReplayRound {
                        calls: vec![crate::tool_replay::ReplayCall {
                            id: id.into(),
                            ui_id: id.into(),
                            name: "kivai_read_file".into(),
                            arguments: "{\"path\":\"a.rs\"}".into(),
                            result: result.into(),
                            source: crate::domain::ToolSource::Deep,
                            outcome: Some(crate::domain::ToolOutcome::Ok),
                            summary: String::new(),
                            result_chars: chars,
                            archive_id: archive.into(),
                            wire: None,
                        }],
                    }
                };
                let file_row = db::NewToolResultFile {
                    archive_id: "ar_t1_0_0".into(),
                    rel_path: rel_file.clone(),
                    raw_bytes: raw,
                    original_bytes: original,
                    truncated: false,
                };
                db::append_tool_round(
                    conn,
                    &sid,
                    "t1",
                    &make("call-file", "ar_t1_0_0", "文件里的结果", 7),
                    &[],
                    &[],
                    &[file_row],
                )?;
                db::append_tool_round(
                    conn,
                    &sid,
                    "t1",
                    &make("call-inline", "ar_t1_1_0", "内联原文", 99),
                    &[],
                    &[],
                    &[],
                )?;
                let inline_rel =
                    crate::tools::archive::tool_result_rel_path(&sid, "ar_t1_2_0").unwrap();
                db::append_tool_round(
                    conn,
                    &sid,
                    "t1",
                    &make("call-evicted", "ar_t1_2_0", "已经清理", 4),
                    &[],
                    &[],
                    &[db::NewToolResultFile {
                        archive_id: "ar_t1_2_0".into(),
                        rel_path: inline_rel.clone(),
                        raw_bytes: 12,
                        original_bytes: 12,
                        truncated: false,
                    }],
                )?;
                db::mark_tool_result_files_evicted(conn, &["ar_t1_2_0".to_string()])?;
                db::finish_tool_turn(conn, &sid, "t1", true)?;
                let a = db::append_message(conn, &sid, "assistant", "完成", None, None, None)?;
                Ok((a.id, inline_rel))
            })
            .unwrap();
        let _ = inline_rel;

        state
            .with_db(|conn| {
                let from_file = resolve_tool_output(conn, &data_dir, &assistant_id, "call-file")
                    .unwrap()
                    .expect("原始文件命中");
                assert!(!from_file.evicted);
                assert!(from_file.truncated, "超过 256KB 的界面读取要标截断");
                assert!(from_file.output.starts_with('文'));
                assert!(from_file.output.len() <= crate::tools::archive::UI_OUTPUT_MAX_BYTES);

                let inline = resolve_tool_output(conn, &data_dir, &assistant_id, "call-inline")
                    .unwrap()
                    .expect("无文件回退内联 wire 文本");
                assert_eq!(inline.output, "内联原文");
                assert!(inline.truncated, "result_chars 大于内联文本长度时标截断");
                assert!(!inline.evicted);

                let evicted = resolve_tool_output(conn, &data_dir, &assistant_id, "call-evicted")
                    .unwrap()
                    .expect("明细行还在，只是原文已清理");
                assert!(evicted.evicted);
                assert!(evicted.output.is_empty());

                assert!(resolve_tool_output(conn, &data_dir, &assistant_id, "nope")
                    .unwrap()
                    .is_none());
                assert!(resolve_tool_output(conn, &data_dir, "missing-msg", "call-file")
                    .unwrap()
                    .is_none());
                Ok(())
            })
            .unwrap();

        // 预检索/普通对话的界面专用输出：按调用 id 取，不挂在工具链上。
        save_ui_tool_outputs(
            state,
            &sid,
            &[crate::domain::ToolOutputRecord {
                call_id: "ui-call-1".into(),
                output: "预检索结果".into(),
                truncated: false,
            }],
        );
        state
            .with_db(|conn| {
                let ui = resolve_tool_output(conn, &data_dir, &assistant_id, "ui-call-1")
                    .unwrap()
                    .expect("界面专用行命中");
                assert_eq!(ui.output, "预检索结果");
                assert!(!ui.evicted);
                assert!(!ui.truncated);
                Ok(())
            })
            .unwrap();

        ts.finish();
    }
}
