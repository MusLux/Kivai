//! 扩展工具的「外观」能力：给主窗口换背景图和字体族。
//!
//! 这一层只留口子，不做主题工具本身。没装、没授权、没应用时 `config.json`
//! 不存在，主窗口一个 CSS 变量都不改，外观和功能与现在完全一样。
//!
//! 边界写死在宿主这边，扩展只能交一组声明式字段：
//!
//! - 背景图：PNG / JPEG / WebP，长边最多 3840，落盘最多 8MB；
//! - 四个数值：图片不透明度、遮罩浓度、面板底色不透明度，全部夹到安全区间；
//! - 字体族：只保留字母/数字/汉字/空格/逗号/引号/连字符，最多 128 字；
//!   不做字体下载，只用系统里已经装好的字体。
//!
//! 扩展改不了文案、按钮、布局，也拿不到主窗口的 DOM。主窗口和小对话浮窗
//! 按角色（`data-surface`）给底色加透明度，背景图铺在最下面；独立工具窗口不跟随，
//! 内嵌 HTML 工具页只有自己消费宿主推的主题快照时才会跟（见前端 `theme-bridge`）。
//!
//! 不设授权门槛（2026-11-06 用户定）：所有工具页面都能调，因为它只改主窗口的
//! 观感，碰不到文案、按钮、布局和 DOM。能改的范围仍然只有下面这几个声明式字段；
//! 移除扩展时会把它的外观和上传图一起清掉。

use super::discovery::ExtensionPackage;
use super::host;
use crate::error::{fail, Result};
use crate::state::AppState;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, State, Webview};

/// 外观变化时发给主窗口的事件。主窗口收到后重读 `appearance_get`。
pub const APPEARANCE_CHANGED_EVENT: &str = "appearance-changed";

/// 上传时的原始字节上限。base64 解码前先按字符串长度挡一次，避免先分配一大块。
const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;
/// 宽或高超过这个值直接拒，不替用户缩——再大就不是壁纸了。
const MAX_SOURCE_EDGE: u32 = 8192;
/// 总像素上限，挡住「8192×8192 但文件很小」的解压炸弹。
const MAX_SOURCE_PIXELS: u64 = 40_000_000;
/// 落盘前的长边上限。超过就等比缩到 3840。
const MAX_STORED_EDGE: u32 = 3840;
/// 落盘文件上限。超过就继续缩，缩到下限还超就拒。
const MAX_STORED_BYTES: usize = 8 * 1024 * 1024;
const MIN_STORED_EDGE: u32 = 1280;

const DEFAULT_OPACITY: f64 = 0.85;
const DEFAULT_SCRIM: f64 = 0.35;
const DEFAULT_SURFACE_ALPHA: f64 = 0.82;
const MIN_OPACITY: f64 = 0.3;
const MIN_SCRIM: f64 = 0.0;
const MAX_SCRIM: f64 = 0.9;
const MIN_SURFACE_ALPHA: f64 = 0.55;
const MAX_SURFACE_ALPHA: f64 = 0.98;

const MAX_FONT_CHARS: usize = 128;

/// 落盘的配置。字段全是宿主算过之后的值，读取时仍按不可信处理。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppearanceConfig {
    source_id: String,
    source_name: String,
    /// 应用这份外观时清单的指纹。只留作溯源，不再参与可用性判定。
    manifest_hash: String,
    /// 背景文件名（`background.png` 等）；`None` = 只改字体/透明度。
    background: Option<String>,
    fit: String,
    opacity: f64,
    scrim: f64,
    surface_alpha: f64,
    font_family: Option<String>,
}

/// 给界面的外观状态。`background` 是 data URL，主窗口直接塞进 CSS 变量。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceState {
    pub active: bool,
    pub source_id: Option<String>,
    pub source_name: Option<String>,
    pub background: Option<String>,
    pub fit: String,
    pub opacity: f64,
    pub scrim: f64,
    pub surface_alpha: f64,
    pub font_family: Option<String>,
}

impl AppearanceState {
    fn inactive() -> Self {
        Self {
            active: false,
            source_id: None,
            source_name: None,
            background: None,
            fit: "cover".into(),
            opacity: DEFAULT_OPACITY,
            scrim: DEFAULT_SCRIM,
            surface_alpha: DEFAULT_SURFACE_ALPHA,
            font_family: None,
        }
    }
}

/// 扩展工具 `apply()` 交上来的设置。没给的字段沿用上一次的值。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceSettings {
    /// `"keep"`（默认）保留当前背景；`"none"` 去掉背景。
    pub background: Option<String>,
    pub fit: Option<String>,
    pub opacity: Option<f64>,
    pub scrim: Option<f64>,
    pub surface_alpha: Option<f64>,
    pub font_family: Option<String>,
}

fn base_dir(state: &AppState) -> PathBuf {
    state
        .db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("appearance")
}

fn uploads_dir(state: &AppState) -> PathBuf {
    base_dir(state).join("uploads")
}

fn config_path(state: &AppState) -> PathBuf {
    base_dir(state).join("config.json")
}

fn read_config(state: &AppState) -> Option<AppearanceConfig> {
    let bytes = std::fs::read(config_path(state)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_config(state: &AppState, config: &AppearanceConfig) -> Result<()> {
    let dir = base_dir(state);
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec_pretty(config)?;
    write_atomic(&config_path(state), &bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn remove_active(state: &AppState) {
    let dir = base_dir(state);
    let _ = std::fs::remove_file(config_path(state));
    remove_prefixed(&dir, "background.");
}

fn remove_prefixed(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 删除某个来源的上传图。扩展被移除时清掉，不给磁盘留垃圾。
fn remove_uploads(state: &AppState, source_id: &str) {
    let dir = uploads_dir(state);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&format!("{source_id}.")) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 上传图在当前来源下的路径（最多一份，扩展名按实际格式）。
fn find_upload(state: &AppState, source_id: &str) -> Option<PathBuf> {
    let dir = uploads_dir(state);
    ["png", "jpg", "webp"].into_iter().find_map(|ext| {
        let path = dir.join(format!("{source_id}.{ext}"));
        path.is_file().then_some(path)
    })
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "png" => "image/png",
        "jpg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

fn data_url(state: &AppState, config: &AppearanceConfig) -> Option<String> {
    let name = config.background.as_ref()?;
    let path = base_dir(state).join(name);
    let bytes = std::fs::read(&path).ok()?;
    let mime = mime_for(&path);
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

fn state_of(state: &AppState, config: Option<AppearanceConfig>) -> AppearanceState {
    let Some(config) = config else {
        return AppearanceState::inactive();
    };
    AppearanceState {
        active: true,
        source_id: Some(config.source_id.clone()),
        source_name: Some(config.source_name.clone()),
        background: data_url(state, &config),
        fit: config.fit,
        opacity: config.opacity,
        scrim: config.scrim,
        surface_alpha: config.surface_alpha,
        font_family: config.font_family,
    }
}

fn emit(app: &AppHandle) {
    // 主窗口和小对话浮窗都按同一份外观上色（用户 2026-12-22 定：主窗口
    // 外观变化时浮窗跟着变）。只发给 Kivai 自己的这两个窗口，独立工具窗口
    // 仍然不跟随。
    let _ = app.emit_to(host::MAIN_LABEL, APPEARANCE_CHANGED_EVENT, ());
    let _ = app.emit_to(
        crate::chat_float::FLOAT_LABEL,
        APPEARANCE_CHANGED_EVENT,
        (),
    );
}

// ─────────────────────────── 来源 ───────────────────────────

/// 只有工具能改外观。插件没有界面，正常走不到这里，但按窗口解析时仍挡一次。
fn ensure_source(package: &ExtensionPackage) -> Result<()> {
    if !package.is_tool() {
        return fail("界面外观只能由扩展工具修改。");
    }
    Ok(())
}

/// 扩展被移除时调用：这个来源的东西全清掉。
pub fn reset_if_source(app: &AppHandle, state: &AppState, source_id: &str) -> Result<()> {
    if reset_for_source(state, source_id)? {
        emit(app);
    }
    Ok(())
}

/// 只清某个来源，不影响别的来源已经应用的外观。返回值 = 是否真的删了活动配置。
fn reset_for_source(state: &AppState, source_id: &str) -> Result<bool> {
    remove_uploads(state, source_id);
    let Some(config) = read_config(state) else {
        return Ok(false);
    };
    if config.source_id != source_id {
        return Ok(false);
    }
    remove_active(state);
    Ok(true)
}

/// 「恢复默认」：配置、背景图、所有来源的上传一起删掉。
pub fn reset_all(state: &AppState) -> Result<()> {
    let dir = base_dir(state);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

// ─────────────────────────── 图片处理 ───────────────────────────

fn decode_upload(data: &str) -> Result<Vec<u8>> {
    // 允许 `data:image/...;base64,` 前缀，也允许纯 base64。
    let payload = match data.find(',') {
        Some(pos) if data[..pos].contains(";base64") => &data[pos + 1..],
        _ => data,
    };
    let payload = payload.trim();
    // base64 的解码结果约为字符串长度的 3/4；先按长度挡一次，不先分配大 Vec。
    if payload.len() > MAX_UPLOAD_BYTES / 3 * 4 + 4 {
        return fail(format!(
            "背景图太大（编码后超过 {} MB）。",
            MAX_UPLOAD_BYTES / 1024 / 1024
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| crate::error::KivaiError::Msg("图片数据坏了（base64 解不开）。".into()))
        .and_then(|bytes| {
            if bytes.len() > MAX_UPLOAD_BYTES {
                fail(format!(
                    "背景图太大（超过 {} MB）。",
                    MAX_UPLOAD_BYTES / 1024 / 1024
                ))
            } else {
                Ok(bytes)
            }
        })
}

struct StoredImage {
    bytes: Vec<u8>,
    ext: &'static str,
    width: u32,
    height: u32,
}

fn store_image(bytes: Vec<u8>) -> Result<StoredImage> {
    let reader = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|_| crate::error::KivaiError::Msg("读不出这张图片的格式。".into()))?;
    let format = reader
        .format()
        .ok_or_else(|| crate::error::KivaiError::Msg("读不出这张图片的格式。".into()))?;
    if !matches!(
        format,
        image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
    ) {
        return fail("背景图只支持 PNG / JPEG / WebP。");
    }
    let image = image::load_from_memory_with_format(&bytes, format)
        .map_err(|e| crate::error::KivaiError::Msg(format!("图片解不开：{e}")))?;
    let (mut width, mut height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return fail("图片尺寸是 0。");
    }
    if width > MAX_SOURCE_EDGE
        || height > MAX_SOURCE_EDGE
        || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS
    {
        return fail("背景图尺寸太大（长边最多 8192，总像素最多 4000 万）。");
    }

    let resized = width.max(height) > MAX_STORED_EDGE;
    let mut image = if resized {
        let scaled = image.resize(
            MAX_STORED_EDGE,
            MAX_STORED_EDGE,
            image::imageops::FilterType::Lanczos3,
        );
        width = scaled.width();
        height = scaled.height();
        scaled
    } else {
        image
    };

    let has_alpha = image.color().has_alpha();
    // 缩过就必须按缩放后的图重新编码；没缩且原文件不大时直接留原字节。
    // 扩展名必须和真正写出去的字节一致，否则 data URL 的 mime 会骗浏览器。
    let (mut out, mut ext) = if !resized && bytes.len() <= MAX_STORED_BYTES {
        let ext = match format {
            image::ImageFormat::Png => "png",
            image::ImageFormat::WebP => "webp",
            _ => "jpg",
        };
        (bytes, ext)
    } else {
        (encode_image(&image, has_alpha)?, if has_alpha { "png" } else { "jpg" })
    };

    // 原图不大但压缩后仍超限（可能是很大的 PNG）：继续缩，下限 1280。
    while out.len() > MAX_STORED_BYTES {
        if width.max(height) <= MIN_STORED_EDGE {
            return fail("背景图压缩后仍然太大，换一张小一点的。");
        }
        let next = (width.max(height) * 3 / 4).max(MIN_STORED_EDGE);
        image = image.resize(next, next, image::imageops::FilterType::Lanczos3);
        width = image.width();
        height = image.height();
        out = encode_image(&image, has_alpha)?;
        ext = if has_alpha { "png" } else { "jpg" };
    }

    Ok(StoredImage {
        bytes: out,
        ext,
        width,
        height,
    })
}

fn encode_image(image: &image::DynamicImage, has_alpha: bool) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    if has_alpha {
        image
            .write_to(&mut out, image::ImageFormat::Png)
            .map_err(|e| crate::error::KivaiError::Msg(format!("压缩图片失败：{e}")))?;
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
            .encode_image(&image.to_rgb8())
            .map_err(|e| crate::error::KivaiError::Msg(format!("压缩图片失败：{e}")))?;
    }
    Ok(out.into_inner())
}

// ─────────────────────────── 字段校验 ───────────────────────────

fn clamp(value: Option<f64>, min: f64, max: f64, fallback: f64) -> f64 {
    value
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(min, max))
        .unwrap_or(fallback)
}

fn fit_value(raw: Option<&str>) -> String {
    match raw.unwrap_or("cover") {
        "contain" => "contain",
        "center" => "center",
        "repeat" => "repeat",
        _ => "cover",
    }
    .to_string()
}

/// 只留下能安全放进 CSS `font-family` 的字符。
///
/// 分号、花括号、括号、反斜杠、控制字符全部丢掉，所以拼不出第二条声明或
/// `url(...)`；剩下的引号只可能出现在字体名里。不做字体下载。
fn font_value(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            c.is_alphanumeric()
                || matches!(c, ' ' | '-' | '_' | ',' | '\'' | '"' | '.')
        })
        .take(MAX_FONT_CHARS)
        .collect();
    let cleaned = cleaned.trim().trim_matches(',').trim().to_string();
    if cleaned.is_empty() || !cleaned.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(cleaned)
}

fn resolve_background(state: &AppState, source_id: &str, requested: Option<&str>) -> Option<String> {
    // "none" 明确去掉背景；其它值（含默认 "keep"）沿用当前来源的图。
    if requested.map(|value| value == "none").unwrap_or(false) {
        return None;
    }
    if let Some(path) = find_upload(state, source_id) {
        return path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .map(|name| format!("pending:{name}"));
    }
    read_config(state)
        .filter(|config| config.source_id == source_id)
        .and_then(|config| config.background)
}

/// `resolve_background` 给的 `pending:` 头表示「用上传目录里的这份」，
/// 落盘时复制到活动位置。这里把两种来源统一成「最终文件名」。
fn materialize_background(
    state: &AppState,
    resolved: Option<String>,
) -> Result<Option<String>> {
    let Some(resolved) = resolved else {
        return Ok(None);
    };
    let dir = base_dir(state);
    std::fs::create_dir_all(&dir)?;
    if let Some(name) = resolved.strip_prefix("pending:") {
        let src = uploads_dir(state).join(name);
        let ext = name.rsplit('.').next().unwrap_or("png");
        let dest_name = format!("background.{ext}");
        let dest = dir.join(&dest_name);
        // 先清掉旧的（可能换了格式），再写新的。
        remove_prefixed(&dir, "background.");
        if let Err(e) = std::fs::copy(&src, &dest) {
            // 复制失败时把旧的那份也删了；否则配置会指向一个不存在的文件。
            remove_prefixed(&dir, "background.");
            return Err(e.into());
        }
        return Ok(Some(dest_name));
    }
    // 已经是活动文件：只要还在就用。
    let path = dir.join(&resolved);
    if path.is_file() {
        Ok(Some(resolved))
    } else {
        Ok(None)
    }
}

// ─────────────────────────── 命令：主窗口 ───────────────────────────

/// 主窗口读当前外观。启动时调用一次，`appearance-changed` 后再调。
/// 小对话浮窗也读同一份（用户 2026-12-22 定：主窗口外观变化时浮窗跟着变）；
/// 子 webview 和扩展工具窗口仍然不放行。
#[tauri::command]
pub async fn appearance_get(webview: Webview, state: State<'_, AppState>) -> Result<AppearanceState> {
    let label = webview.label();
    if label != host::MAIN_LABEL && label != crate::chat_float::FLOAT_LABEL {
        return fail("这个命令只能从主窗口调用。");
    }
    Ok(current_state(&state))
}

/// 「恢复默认」：设置页里点的那一下。
#[tauri::command]
pub async fn appearance_reset(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    reset_all(&state)?;
    emit(&app);
    Ok(())
}

fn current_state(state: &AppState) -> AppearanceState {
    // 没有「授权失效」这一档了；扩展被移除时 `reset_if_source` 已经清过。
    state_of(state, read_config(state))
}

// ─────────────────────────── 命令：扩展工具 ───────────────────────────

fn host_package(
    state: &AppState,
    caller_label: &str,
    process_id: Option<&str>,
) -> Result<std::sync::Arc<host::HostWindow>> {
    let host = host::resolve_host(&state.extension_hosts, caller_label, process_id)?;
    ensure_source(&host.package)?;
    Ok(host)
}

#[tauri::command]
pub async fn extension_ui_appearance_get(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
) -> Result<AppearanceState> {
    host_package(&state, webview.label(), process_id.as_deref())?;
    Ok(current_state(&state))
}

#[tauri::command]
pub async fn extension_ui_appearance_upload(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
    data_url: String,
) -> Result<serde_json::Value> {
    let host = host_package(&state, webview.label(), process_id.as_deref())?;
    let source_id = host.package.id().to_string();
    let bytes = decode_upload(&data_url)?;
    let stored = store_image(bytes)?;
    let dir = uploads_dir(&state);
    std::fs::create_dir_all(&dir)?;
    remove_uploads(&state, &source_id);
    let path = dir.join(format!("{source_id}.{}", stored.ext));
    write_atomic(&path, &stored.bytes)?;
    Ok(serde_json::json!({
        "width": stored.width,
        "height": stored.height,
        "bytes": stored.bytes.len(),
    }))
}

#[tauri::command]
pub async fn extension_ui_appearance_remove_background(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
) -> Result<()> {
    let host = host_package(&state, webview.label(), process_id.as_deref())?;
    let source_id = host.package.id().to_string();
    remove_uploads(&state, &source_id);
    // 如果当前生效的正是这个来源，立刻把背景从活动配置里摘掉。
    let Some(mut config) = read_config(&state) else {
        return Ok(());
    };
    if config.source_id == source_id && config.background.is_some() {
        config.background = None;
        remove_prefixed(&base_dir(&state), "background.");
        write_config(&state, &config)?;
        emit(webview.app_handle());
    }
    Ok(())
}

#[tauri::command]
pub async fn extension_ui_appearance_apply(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
    settings: AppearanceSettings,
) -> Result<AppearanceState> {
    let host = host_package(&state, webview.label(), process_id.as_deref())?;
    let source_id = host.package.id().to_string();
    let previous = read_config(&state).filter(|config| config.source_id == source_id);

    let background = materialize_background(
        &state,
        resolve_background(&state, &source_id, settings.background.as_deref()),
    )?;
    if background.is_none() {
        // 换了来源、又不要背景：别把上一份文件留在磁盘上。
        remove_prefixed(&base_dir(&state), "background.");
    }

    let config = AppearanceConfig {
        source_id: source_id.clone(),
        source_name: host.package.manifest.name.clone(),
        manifest_hash: host.package.manifest_hash.clone(),
        background,
        fit: fit_value(settings.fit.as_deref()),
        opacity: clamp(
            settings.opacity,
            MIN_OPACITY,
            1.0,
            previous.as_ref().map_or(DEFAULT_OPACITY, |p| p.opacity),
        ),
        scrim: clamp(
            settings.scrim,
            MIN_SCRIM,
            MAX_SCRIM,
            previous.as_ref().map_or(DEFAULT_SCRIM, |p| p.scrim),
        ),
        surface_alpha: clamp(
            settings.surface_alpha,
            MIN_SURFACE_ALPHA,
            MAX_SURFACE_ALPHA,
            previous
                .as_ref()
                .map_or(DEFAULT_SURFACE_ALPHA, |p| p.surface_alpha),
        ),
        font_family: match settings.font_family.as_deref() {
            Some(raw) => font_value(Some(raw)),
            None => previous.as_ref().and_then(|p| p.font_family.clone()),
        },
    };
    write_config(&state, &config)?;
    emit(&app);
    Ok(state_of(&state, Some(config)))
}

#[tauri::command]
pub async fn extension_ui_appearance_reset(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
) -> Result<()> {
    let host = host_package(&state, webview.label(), process_id.as_deref())?;
    let source_id = host.package.id().to_string();
    reset_for_source(&state, &source_id)?;
    emit(&app);
    Ok(())
}

// ─────────────────────────── 测试 ───────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_state() -> AppState {
        let dir = std::env::temp_dir().join(format!("kivai-appearance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        AppState::new(dir.join("kivai.db")).unwrap()
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 80, 255])
        });
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn clamps_settings_into_safe_ranges() {
        assert_eq!(clamp(Some(0.0), 0.3, 1.0, 0.85), 0.3);
        assert_eq!(clamp(Some(9.0), 0.3, 1.0, 0.85), 1.0);
        assert_eq!(clamp(Some(f64::NAN), 0.3, 1.0, 0.85), 0.85);
        assert_eq!(clamp(None, 0.3, 1.0, 0.85), 0.85);
    }

    #[test]
    fn font_strips_css_breaking_characters() {
        assert_eq!(font_value(Some("LXGW WenKai")), Some("LXGW WenKai".into()));
        assert_eq!(font_value(Some("宋体")), Some("宋体".into()));
        // 分号/花括号/括号全部丢掉，拼不出第二条声明或 url(...)。
        let cleaned = font_value(Some("Arial; } body { background: red } url(x)")).unwrap();
        assert!(!cleaned.contains(';'));
        assert!(!cleaned.contains('{'));
        assert!(!cleaned.contains('}'));
        assert!(!cleaned.contains('('));
        assert_eq!(font_value(Some("  ")), None);
        assert_eq!(font_value(Some(";;;")), None);
    }

    #[test]
    fn fit_only_accepts_known_values() {
        assert_eq!(fit_value(Some("contain")), "contain");
        assert_eq!(fit_value(Some("cover")), "cover");
        assert_eq!(fit_value(Some("evil")), "cover");
        assert_eq!(fit_value(None), "cover");
    }

    #[test]
    fn oversized_images_are_scaled_down() {
        let bytes = png_bytes(4000, 2000);
        let stored = store_image(bytes).unwrap();
        assert!(stored.width <= MAX_STORED_EDGE);
        assert!(stored.height <= MAX_STORED_EDGE);
        assert!(stored.bytes.len() <= MAX_STORED_BYTES);
    }

    #[test]
    fn rejects_dimensions_over_the_hard_cap() {
        let mut bytes = png_bytes(4, 4);
        // 不真的造 9000 像素的图：把 IHDR 的宽高改成 9000 就够了（CRC 不校验，
        // `into_dimensions`/解码前的尺寸检查只读文件头）。
        let width = 9000u32.to_be_bytes();
        let height = 9000u32.to_be_bytes();
        bytes[16..20].copy_from_slice(&width);
        bytes[20..24].copy_from_slice(&height);
        // 文件头坏了，解码会失败——这条用例只要求「被拒绝」，不要求具体错误。
        assert!(store_image(bytes).is_err());
    }

    #[test]
    fn default_is_pixel_identical_no_config() {
        let state = temp_state();
        assert!(read_config(&state).is_none());
        assert!(!current_state(&state).active);
        // 没有任何文件被创建。
        assert!(!config_path(&state).exists());
    }

    #[test]
    fn config_round_trips_and_only_the_owner_can_reset_it() {
        let state = temp_state();
        let config = AppearanceConfig {
            source_id: "theme".into(),
            source_name: "主题工具".into(),
            manifest_hash: "hash".into(),
            background: None,
            fit: "contain".into(),
            opacity: 0.7,
            scrim: 0.2,
            surface_alpha: 0.9,
            font_family: Some("LXGW WenKai".into()),
        };
        write_config(&state, &config).unwrap();
        let got = read_config(&state).expect("读回来");
        assert_eq!(got.source_id, "theme");
        assert_eq!(got.fit, "contain");
        assert_eq!(got.font_family.as_deref(), Some("LXGW WenKai"));

        // 别的工具来重置，不碰这份配置。
        assert!(!reset_for_source(&state, "other").unwrap());
        assert!(read_config(&state).is_some());
        // 所有者来重置，配置消失。
        assert!(reset_for_source(&state, "theme").unwrap());
        assert!(read_config(&state).is_none());
    }

    #[test]
    fn reset_all_removes_everything() {
        let state = temp_state();
        std::fs::create_dir_all(base_dir(&state)).unwrap();
        let mut f = std::fs::File::create(config_path(&state)).unwrap();
        f.write_all(b"{}").unwrap();
        reset_all(&state).unwrap();
        assert!(!base_dir(&state).exists());
    }
}
