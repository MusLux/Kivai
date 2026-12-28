//! 用户在输入框里添加的附件。
//!
//! 三种入口（文件选择器 / 拖拽 / 粘贴）最后都汇到这里：
//!
//! 1. [`from_path_async`]：用户挑的一个文件。按**内容**（不是扩展名）判断图片；
//!    不是图片就认文档（PDF/PPTX/DOCX 在本地抽成文字）或常见编码的文本
//!    （UTF-8 / GBK / Big5 / Shift_JIS 等，自动识别），都不像就给一句能照着做的拒绝。
//! 2. [`from_base64_async`]：粘贴进来的内容没有路径，前端把字节转成 base64 送进来。
//! 3. [`prepare`]：发消息时前端把刚才那些附件原样带回来，这里重新校验一遍，
//!    变成可以直接进请求、进数据库的 [`PreparedAttachments`]。
//!
//! 图片的缩放/编码/缩略图**全部复用 [`crate::capture`]**：用户加的图和模型自己
//! 截的图在请求里是同一种形状，上限也只有一处定义。
//!
//! ## 为什么不走工作目录白名单
//!
//! 工作目录那道门禁管的是「模型自己去读用户电脑上的东西」。附件是**用户亲手挑的**
//! ——他在文件选择器里点开、把文件拖进窗口、或者自己按了粘贴——这一下就是授权。
//! 再拿工作目录去拦，会出现「用户拖进来的文件加不上」这种说不通的场面。
//!
//! ## 文本附件跟着深度AI 开关
//!
//! 文本/文档附件的正文不再是「塞进上下文的一段话」，而是**入库 + 引用**，由
//! `kivai_read_file(attachment=...)` 按需读。那个工具只在深度AI 里存在，所以
//! 深度AI 关着时文本附件在添加这一步就拒绝（图片不受影响）：不抽取、不落库，
//! 也不产生一个永远读不到的引用。判据只有 `crate::deep::enabled` 一处，
//! 由命令层算好传进来。

use crate::capture::{self, CapturedImage};
use crate::document::{self, Detected, PagePolicy};
use crate::voice::file_audio;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use crate::tools::ToolFailure;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use tokio_util::sync::CancellationToken;

/// 一条消息最多带这么多个附件。
pub const MAX_ATTACHMENTS: usize = 8;

/// 文本附件的原文件上限（字节）。
///
/// 再大的文件不该塞进聊天：一张几十页的 PDF/日志进去，上下文会被它一个人占满。
/// 这种情况的出路是让模型去工作目录里读（`kivai_read_file` 有分段参数）。
pub const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;

/// 文本进上下文后最多这么多字符。超出部分截断并注明——**静默截断**是最坏的做法，
/// 模型会以为它看完了全文，然后基于半截内容下结论。
pub const MAX_TEXT_CHARS: usize = 200_000;

/// 刚加进输入框时给前端的样子。图片同时带缩略图（预览）和完整图（发消息时带回）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDto {
    /// `"image"`、`"text"` 或 `"audio"`。
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// 图片：缩略图的 data URL（`data:image/jpeg;base64,...`），只给界面预览。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /// 图片：完整图，纯 base64（不带前缀）。发消息时原样带回来。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// 文本：原文（可能已截断）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 音频：暂存文件的引用（发消息时原样带回来）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// 音频：时长（毫秒），给界面显示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 文本是否被截断。
    pub truncated: bool,
}

/// 音频附件的暂存目录（数据目录下）。加进来时先放这里，发消息时挪进库里的
/// 正式文件并换名；没发出去的由启动时的 [`crate::db::sweep_audio_store`] 清掉。
pub fn audio_store_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("attachment-audio")
}

/// 暂存音频的路径。`handle` 只允许 ASCII 字母数字和 `-` `_`（≤ 64），
/// 挡掉路径穿越；不合法返回 `None`。
pub fn staged_audio_path(audio_dir: &Path, handle: &str) -> Option<PathBuf> {
    let handle = handle.trim();
    if handle.is_empty()
        || handle.len() > 64
        || !handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(audio_dir.join(format!("{handle}.wav")))
}

fn read_file_prefix(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

fn audio_dto(name: String, handle: &str, size: u64, info: &file_audio::WavInfo) -> AttachmentDto {
    AttachmentDto {
        kind: "audio".into(),
        name,
        mime: "audio/wav".into(),
        size,
        width: None,
        height: None,
        thumb: None,
        data: None,
        text: None,
        handle: Some(handle.to_string()),
        duration_ms: Some(info.duration_ms),
        truncated: false,
    }
}

/// 深度AI 关着时，音频附件在添加这一步就拒绝（转写工具只在深度AI 里）。
fn audio_needs_deep_ai(name: &str) -> ToolFailure {
    ToolFailure::failed(format!(
        "「{name}」是音频附件，要转写它的内容得先打开深度AI。\
         深度AI 关着时只能添加图片；打开后再添加这个音频。"
    ))
}

/// 用户挑的一个文件 → 附件（同步版，测试用）。
#[cfg(test)]
pub fn from_path(path: &str) -> Result<AttachmentDto, ToolFailure> {
    let p = std::path::Path::new(path);
    let meta = std::fs::metadata(p)
        .map_err(|e| ToolFailure::failed(format!("读不到「{path}」的信息：{e}")))?;
    if !meta.is_file() {
        return Err(ToolFailure::failed(format!("「{path}」不是一个文件。")));
    }

    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());

    // 图片上限比文本宽松得多，所以先按图片的上限卡一道。真是文本的话下面还会
    // 用 `MAX_TEXT_BYTES` 再卡一次——这里只是保证不会为了判断类型把几百 MB
    // 读进内存。
    if meta.len() > capture::MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "「{name}」有 {}，超过附件上限 {}。先缩小它，或者改用深度AI 让模型去读。",
            crate::tools::human_size(meta.len()),
            crate::tools::human_size(capture::MAX_FILE_BYTES)
        )));
    }

    let bytes = std::fs::read(p)
        .map_err(|e| ToolFailure::failed(format!("读不了「{name}」：{e}")))?;

    from_bytes(&name, bytes)
}

/// [`from_path`] 的异步版：读盘和文档抽取都不在命令线程上做。
///
/// `allow_text` 是深度AI 开关（判据只在命令层算一次）：关着时只放图片。
pub async fn from_path_async(
    path: String,
    allow_text: bool,
    ocr: Option<Arc<dyn document::PageOcr>>,
    audio_dir: &Path,
) -> Result<AttachmentDto, ToolFailure> {
    let p = PathBuf::from(&path);
    let meta = std::fs::metadata(&p)
        .map_err(|e| ToolFailure::failed(format!("读不到「{path}」的信息：{e}")))?;
    if !meta.is_file() {
        return Err(ToolFailure::failed(format!("「{path}」不是一个文件。")));
    }

    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());

    // 先看文件头：音频（上限 200 MB）和「非 WAV 音频」都在这之前判断，
    // 不让它们掉进图片/文档的 20 MB 上限和文本解码。
    let prefix_path = p.clone();
    let name_for_prefix = name.clone();
    let prefix = tokio::task::spawn_blocking(move || read_file_prefix(&prefix_path))
        .await
        .map_err(|e| ToolFailure::failed(format!("读「{name_for_prefix}」时出错：{e}")))?
        .map_err(|e| ToolFailure::failed(format!("读不了「{name_for_prefix}」：{e}")))?;
    if file_audio::looks_like_wav(&prefix) {
        if !allow_text {
            return Err(audio_needs_deep_ai(&name));
        }
        let total = meta.len();
        if total > file_audio::MAX_AUDIO_BYTES {
            return Err(ToolFailure::failed(format!(
                "音频「{name}」有 {}，超过上限 {}。先用外部工具截短或转成更小的 WAV 再试。",
                crate::tools::human_size(total),
                crate::tools::human_size(file_audio::MAX_AUDIO_BYTES)
            )));
        }
        let info = file_audio::inspect_wav_prefix(&name, &prefix, total)
            .map_err(|e| ToolFailure::failed(format!("「{name}」不能添加：{e}")))?;
        let handle = crate::db::new_id();
        let dir = audio_dir.to_path_buf();
        let handle_for_task = handle.clone();
        let src = p.clone();
        let name_for_task = name.clone();
        tokio::task::spawn_blocking(move || -> Result<(), ToolFailure> {
            std::fs::create_dir_all(&dir).map_err(|e| {
                ToolFailure::failed(format!("建不了音频暂存目录（{}）：{e}", dir.display()))
            })?;
            let dest = dir.join(format!("{handle_for_task}.wav"));
            std::fs::copy(&src, &dest)
                .map(|_| ())
                .map_err(|e| ToolFailure::failed(format!("保存音频「{name_for_task}」时出错：{e}")))
        })
        .await
        .map_err(|e| ToolFailure::failed(format!("处理音频「{name}」时出错：{e}")))??;
        return Ok(audio_dto(name, &handle, total, &info));
    }
    if let Some(hint) = file_audio::non_wav_audio_hint(&name, &prefix) {
        return Err(ToolFailure::failed(hint));
    }

    if meta.len() > capture::MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "「{name}」有 {}，超过附件上限 {}。先缩小它，或者改用深度AI 让模型去读。",
            crate::tools::human_size(meta.len()),
            crate::tools::human_size(capture::MAX_FILE_BYTES)
        )));
    }

    let read_path = p.clone();
    let name_for_read = name.clone();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(&read_path))
        .await
        .map_err(|e| ToolFailure::failed(format!("读「{name_for_read}」时出错：{e}")))?
        .map_err(|e| ToolFailure::failed(format!("读不了「{name_for_read}」：{e}")))?;

    from_bytes_async(name, bytes, allow_text, ocr, audio_dir).await
}

/// 从字节判断是图片、文档还是文本（同步版，测试用）。
///
/// 路径和剪贴板两条路共用：剪贴板里拖过来的可能是图片（截图工具复制的），也可能是
/// 一个文件（Explorer 里复制的），没有路径可查，只能看内容。
#[cfg(test)]
pub fn from_bytes(name: &str, bytes: Vec<u8>) -> Result<AttachmentDto, ToolFailure> {
    if bytes.len() as u64 > capture::MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "「{name}」有 {}，超过附件上限 {}。",
            crate::tools::human_size(bytes.len() as u64),
            crate::tools::human_size(capture::MAX_FILE_BYTES)
        )));
    }
    if looks_like_image(&bytes) {
        return image_dto(name.to_string(), bytes);
    }
    match document::detect_bytes(name, &bytes) {
        Detected::Document(kind) => {
            let source_len = bytes.len() as u64;
            let ex = document::extract_blocking(
                bytes,
                kind,
                None,
                PagePolicy::Attachment,
                document::Limits::ATTACHMENT,
                &CancellationToken::new(),
                // 同步入口没有轮次上下文，拿不到识别引擎；扫描版附件请走异步入口。
                None,
            )
            .map_err(|e| ToolFailure::failed(format!("「{name}」{e}")))?;
            Ok(document_dto(name.to_string(), source_len, ex))
        }
        Detected::Unsupported(err) => Err(ToolFailure::failed(format!("「{name}」{err}"))),
        Detected::NotDocument => text_dto(name.to_string(), bytes),
    }
}

/// [`from_bytes`] 的异步版：图片解码和文档抽取进 `spawn_blocking`。
///
/// `allow_text = false`（深度AI 关着）时：图片照常添加，其余在**抽取之前**就
/// 拒绝——不解析、不截断、不产生一个之后读不到的引用。
pub async fn from_bytes_async(
    name: String,
    bytes: Vec<u8>,
    allow_text: bool,
    ocr: Option<Arc<dyn document::PageOcr>>,
    audio_dir: &Path,
) -> Result<AttachmentDto, ToolFailure> {
    if file_audio::looks_like_wav(&bytes) {
        if !allow_text {
            return Err(audio_needs_deep_ai(&name));
        }
        let total = bytes.len() as u64;
        if total > file_audio::MAX_AUDIO_BYTES {
            return Err(ToolFailure::failed(format!(
                "音频「{name}」有 {}，超过上限 {}。先用外部工具截短或转成更小的 WAV 再试。",
                crate::tools::human_size(total),
                crate::tools::human_size(file_audio::MAX_AUDIO_BYTES)
            )));
        }
        let info = file_audio::inspect_wav_prefix(&name, &bytes, total)
            .map_err(|e| ToolFailure::failed(format!("「{name}」不能添加：{e}")))?;
        let handle = crate::db::new_id();
        let dir = audio_dir.to_path_buf();
        let handle_for_task = handle.clone();
        let name_for_task = name.clone();
        tokio::task::spawn_blocking(move || -> Result<(), ToolFailure> {
            std::fs::create_dir_all(&dir).map_err(|e| {
                ToolFailure::failed(format!("建不了音频暂存目录（{}）：{e}", dir.display()))
            })?;
            let dest = dir.join(format!("{handle_for_task}.wav"));
            std::fs::write(&dest, &bytes)
                .map_err(|e| ToolFailure::failed(format!("保存音频「{name_for_task}」时出错：{e}")))
        })
        .await
        .map_err(|e| ToolFailure::failed(format!("处理音频「{name}」时出错：{e}")))??;
        return Ok(audio_dto(name, &handle, total, &info));
    }
    if let Some(hint) = file_audio::non_wav_audio_hint(&name, &bytes) {
        return Err(ToolFailure::failed(hint));
    }
    if bytes.len() as u64 > capture::MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "「{name}」有 {}，超过附件上限 {}。",
            crate::tools::human_size(bytes.len() as u64),
            crate::tools::human_size(capture::MAX_FILE_BYTES)
        )));
    }
    if looks_like_image(&bytes) {
        let name_for_task = name.clone();
        return tokio::task::spawn_blocking(move || image_dto(name_for_task, bytes))
            .await
            .map_err(|e| ToolFailure::failed(format!("处理「{name}」时出错：{e}")))?;
    }
    // 图片已经在上面的分支里放行；到这里的是文本/文档。深度AI 关着时连检测都不做。
    if !allow_text {
        return Err(text_needs_deep_ai(&name));
    }
    match document::detect_bytes(&name, &bytes) {
        Detected::Document(kind) => {
            let source_len = bytes.len() as u64;
            let ex = document::extract_owned(
                bytes,
                kind,
                None,
                PagePolicy::Attachment,
                document::Limits::ATTACHMENT,
                CancellationToken::new(),
                ocr,
            )
            .await
            .map_err(|e| ToolFailure::failed(format!("「{name}」{e}")))?;
            Ok(document_dto(name, source_len, ex))
        }
        Detected::Unsupported(err) => Err(ToolFailure::failed(format!("「{name}」{err}"))),
        Detected::NotDocument => text_dto(name, bytes),
    }
}

/// 粘贴进来的内容：前端只能给字节（base64）。
#[cfg(test)]
pub fn from_base64(name: &str, data: &str) -> Result<AttachmentDto, ToolFailure> {
    let bytes = decode_base64(data)?;
    let name = if name.trim().is_empty() {
        "粘贴的文件"
    } else {
        name.trim()
    };
    from_bytes(name, bytes)
}

/// [`from_base64`] 的异步版。
pub async fn from_base64_async(
    name: &str,
    data: &str,
    allow_text: bool,
    ocr: Option<Arc<dyn document::PageOcr>>,
    audio_dir: &Path,
) -> Result<AttachmentDto, ToolFailure> {
    let bytes = decode_base64(data)?;
    let name = if name.trim().is_empty() {
        "粘贴的文件"
    } else {
        name.trim()
    };
    from_bytes_async(name.to_string(), bytes, allow_text, ocr, audio_dir).await
}

/// 深度AI 关着时，文本/文档附件在添加这一步就拒绝。
///
/// 措辞要点：说清楚「为什么不行」和「怎么办」，不要让用户以为文件坏了。图片
/// 不受影响这件事也要写明，否则他会以为附件功能整个关了。
fn text_needs_deep_ai(name: &str) -> ToolFailure {
    ToolFailure::failed(format!(
        "「{name}」是文本或文档附件，要读它的内容得先打开深度AI。\
         深度AI 关着时只能添加图片；打开后再添加这个文件，或者把内容直接粘贴进输入框。"
    ))
}

fn looks_like_image(bytes: &[u8]) -> bool {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.format())
        .is_some()
}

fn image_dto(name: String, bytes: Vec<u8>) -> Result<AttachmentDto, ToolFailure> {
    let image = capture::load_image_bytes(&name, bytes)?;
    let data = base64::engine::general_purpose::STANDARD.encode(&image.bytes);
    let thumb = format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&image.thumb)
    );
    Ok(AttachmentDto {
        kind: "image".into(),
        name,
        mime: image.mime.to_string(),
        size: image.bytes.len() as u64,
        width: Some(image.width),
        height: Some(image.height),
        thumb: Some(thumb),
        data: Some(data),
        text: None,
        handle: None,
        duration_ms: None,
        truncated: false,
    })
}

/// 抽好的文档文字 → 附件。来源前缀写在正文最前面：附件落库后原路径就丢了，
/// 模型得知道这段话是怎么来的、哪里不完整。
fn document_dto(
    name: String,
    source_len: u64,
    ex: document::Extraction,
) -> AttachmentDto {
    // 先截正文，再拼前缀：前缀不占 20 万字的正文预算。
    let (text, cut) = truncate_chars(ex.text, MAX_TEXT_CHARS);
    let truncated = ex.truncated || cut;
    let mut prefix = format!("【本地解析：{name}｜{}】", ex.note);
    if truncated {
        prefix.push_str("\n（内容过长，只放了前面一部分。）");
    }
    AttachmentDto {
        kind: "text".into(),
        name,
        mime: "text/plain; charset=utf-8".into(),
        size: source_len,
        width: None,
        height: None,
        thumb: None,
        data: None,
        text: Some(format!("{prefix}\n\n{text}")),
        handle: None,
        duration_ms: None,
        truncated,
    }
}

fn text_dto(name: String, bytes: Vec<u8>) -> Result<AttachmentDto, ToolFailure> {
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err(ToolFailure::failed(format!(
            "「{name}」不是图片或可解析的文档；当文本添加又有 {}，超过上限 {}。\
             大文件让深度AI 去工作目录里分段读更合适。",
            crate::tools::human_size(bytes.len() as u64),
            crate::tools::human_size(MAX_TEXT_BYTES)
        )));
    }
    let size = bytes.len() as u64;
    let decoded = crate::text_encoding::decode(&bytes);
    if decoded.lossy {
        return Err(ToolFailure::failed(format!(
            "「{name}」不是图片，也不是能识别的文本（试过 UTF-8 / GB18030 / Big5 / Shift_JIS 等）；\
             PDF/PPTX/DOCX 和 WAV 音频以外的二进制暂时没法添加。"
        )));
    }
    let raw = decoded.text;
    if raw.contains('\0') {
        return Err(ToolFailure::failed(format!(
            "「{name}」看起来是二进制文件，暂时只能添加图片、文本、WAV 音频和 PDF/PPTX/DOCX 文档。"
        )));
    }
    if raw.trim().is_empty() {
        return Err(ToolFailure::failed(format!("「{name}」是空的，没有内容可添加。")));
    }
    let (text, truncated) = truncate_chars(raw, MAX_TEXT_CHARS);
    Ok(AttachmentDto {
        kind: "text".into(),
        name,
        mime: "text/plain; charset=utf-8".into(),
        size,
        width: None,
        height: None,
        thumb: None,
        data: None,
        text: Some(text),
        handle: None,
        duration_ms: None,
        truncated,
    })
}

/// 超过 `max` 个字符就截断，并告诉调用方截过。
fn truncate_chars(s: String, max: usize) -> (String, bool) {
    if s.chars().count() <= max {
        return (s, false);
    }
    (s.chars().take(max).collect(), true)
}

fn decode_base64(data: &str) -> Result<Vec<u8>, ToolFailure> {
    base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|_| {
            ToolFailure::failed("图片数据坏了（base64 解不开），把它删掉重新添加一次。")
        })
}

/// 发消息时前端带回来的附件。
///
/// 形状刻意和 [`AttachmentDto`] 的前几个字段对得上：前端不用重新组装，把加进来的
/// 那份减掉缩略图就能原样带回来。后端在这里**重新校验**——前端状态是可以被改的，
/// 上限只认这一处。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentArg {
    pub kind: String,
    pub name: String,
    /// 原文的字节数（截断前）。界面加进来时拿到的那个 `size`，原样带回来。
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    /// 音频：添加时返回的暂存引用（`handle`）。
    #[serde(default)]
    pub handle: Option<String>,
    /// 加进来时是否已经截断过（文档抽取超预算、文本超 20 万字）。前端会带回来；
    /// 缺省 false，老前端照样能用。
    #[serde(default)]
    pub truncated: bool,
}

/// 一个文本附件在请求/库里要用的内容。
#[derive(Debug, Clone)]
pub struct TextAttachment {
    pub name: String,
    /// 原文的字节数（截断前）。
    pub size: u64,
    pub content: String,
    pub truncated: bool,
}

/// 一个校验过的音频附件（WAV）。暂存文件在磁盘上，发消息时才挪进正式位置。
#[derive(Debug, Clone)]
pub struct AudioAttachment {
    /// 添加时返回的引用 id，也是暂存文件名。
    #[allow(dead_code)] // 测试用来确认返给前端的就是这个 handle
    pub handle: String,
    pub name: String,
    pub mime: String,
    /// WAV 文件字节数。
    pub size: u64,
    pub duration_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits: u16,
    #[allow(dead_code)] // 测试用来确认格式描述
    pub format_label: String,
    /// 暂存文件的绝对路径（`<data_dir>/attachment-audio/<handle>.wav`）。
    pub staged_path: PathBuf,
}

/// 校验过、可以直接用的附件。
#[derive(Debug, Default)]
pub struct PreparedAttachments {
    /// 图片：`source` 已经改成 [`crate::capture::ImageSource::UserAttachment`]。
    pub images: Vec<CapturedImage>,
    pub texts: Vec<TextAttachment>,
    pub audios: Vec<AudioAttachment>,
}

impl PreparedAttachments {
    pub fn is_empty(&self) -> bool {
        self.images.is_empty() && self.texts.is_empty() && self.audios.is_empty()
    }

    /// 会话标题的种子：一句话都没写、只拖进来一个文件时，用文件名给会话起名。
    pub fn title_seed(&self) -> Option<&str> {
        self.images
            .first()
            .map(|i| i.caption.as_str())
            .or_else(|| self.texts.first().map(|t| t.name.as_str()))
            .or_else(|| self.audios.first().map(|a| a.name.as_str()))
    }
}

/// 把前端带回来的附件重新校验一遍。
pub fn prepare(args: Vec<AttachmentArg>, audio_dir: &Path) -> Result<PreparedAttachments, ToolFailure> {
    if args.len() > MAX_ATTACHMENTS {
        return Err(ToolFailure::failed(format!(
            "一条消息最多带 {MAX_ATTACHMENTS} 个附件，这次有 {} 个。",
            args.len()
        )));
    }

    let mut out = PreparedAttachments::default();
    for arg in args {
        let name = arg.name.trim();
        let name = if name.is_empty() { "附件" } else { name };
        match arg.kind.as_str() {
            "image" => {
                let data = arg.data.as_deref().ok_or_else(|| {
                    ToolFailure::failed(format!("附件「{name}」缺少图片数据，删掉重新添加一次。"))
                })?;
                let bytes = decode_base64(data)?;
                if bytes.len() as u64 > capture::MAX_FILE_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "附件「{name}」有 {}，超过上限 {}。",
                        crate::tools::human_size(bytes.len() as u64),
                        crate::tools::human_size(capture::MAX_FILE_BYTES)
                    )));
                }
                let mut image = capture::load_image_bytes(name, bytes)?;
                image.source = capture::ImageSource::UserAttachment;
                out.images.push(image);
            }
            "text" => {
                let text = arg.text.as_deref().ok_or_else(|| {
                    ToolFailure::failed(format!("附件「{name}」缺少文本内容，删掉重新添加一次。"))
                })?;
                if text.contains('\0') {
                    return Err(ToolFailure::failed(format!(
                        "附件「{name}」看起来是二进制内容，没能添加。"
                    )));
                }
                if text.len() as u64 > MAX_TEXT_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "附件「{name}」有 {}，超过文本附件上限 {}。",
                        crate::tools::human_size(text.len() as u64),
                        crate::tools::human_size(MAX_TEXT_BYTES)
                    )));
                }
                let (content, cut) = truncate_chars(text.to_string(), MAX_TEXT_CHARS);
                out.texts.push(TextAttachment {
                    name: name.to_string(),
                    size: arg.size.unwrap_or(text.len() as u64),
                    content,
                    // 加进来时那次截断（尤其是文档抽取超预算）也要留到库里：
                    // 工具读全文时得能说「库里也只有这么多」。
                    truncated: arg.truncated || cut,
                });
            }
            "audio" => {
                let handle = arg
                    .handle
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .ok_or_else(|| {
                        ToolFailure::failed(format!(
                            "音频附件「{name}」缺少引用，删掉重新添加一次。"
                        ))
                    })?;
                let staged_path = staged_audio_path(audio_dir, handle).ok_or_else(|| {
                    ToolFailure::failed(format!(
                        "音频附件「{name}」的引用不对，删掉重新添加一次。"
                    ))
                })?;
                let meta = std::fs::metadata(&staged_path).map_err(|_| {
                    ToolFailure::failed(format!(
                        "音频附件「{name}」的暂存文件不见了，删掉重新添加一次。"
                    ))
                })?;
                if !meta.is_file() {
                    return Err(ToolFailure::failed(format!(
                        "音频附件「{name}」的暂存文件不见了，删掉重新添加一次。"
                    )));
                }
                if meta.len() > file_audio::MAX_AUDIO_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "音频「{name}」有 {}，超过上限 {}。先用外部工具截短或转成更小的 WAV 再试。",
                        crate::tools::human_size(meta.len()),
                        crate::tools::human_size(file_audio::MAX_AUDIO_BYTES)
                    )));
                }
                let info = file_audio::read_wav_info(&staged_path, meta.len()).map_err(|e| {
                    ToolFailure::failed(format!(
                        "音频附件「{name}」不能用了：{e} 删掉重新添加一次。"
                    ))
                })?;
                out.audios.push(AudioAttachment {
                    handle: handle.to_string(),
                    name: name.to_string(),
                    mime: "audio/wav".into(),
                    size: meta.len(),
                    duration_ms: info.duration_ms,
                    sample_rate: info.sample_rate,
                    channels: info.channels,
                    bits: info.bits,
                    format_label: info.format_label(),
                    staged_path,
                });
            }
            other => {
                return Err(ToolFailure::failed(format!(
                    "不认识的附件类型「{other}」，删掉重新添加一次。"
                )));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-attach-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample_png() -> Vec<u8> {
        let mut img = RgbImage::new(64, 40);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 255) as u8, (y % 255) as u8, 90]);
        }
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_text_file_becomes_a_text_attachment() {
        let dir = temp_dir("text");
        let path = dir.join("notes.txt");
        std::fs::write(&path, "第一行\n第二行").unwrap();
        let got = from_path(path.to_str().unwrap()).unwrap();
        assert_eq!(got.kind, "text");
        assert_eq!(got.name, "notes.txt");
        assert_eq!(got.text.as_deref(), Some("第一行\n第二行"));
        assert!(!got.truncated);
        assert!(got.data.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Big5 / Shift_JIS 的文本附件也要能加：识别出编码后转成 UTF-8 入库。
    #[test]
    fn big5_and_shift_jis_text_files_are_transcoded() {
        let (big5, _, had_errors) = encoding_rs::BIG5.encode("所以市面上支援Big5碼的軟件");
        assert!(!had_errors);
        let got = from_bytes("big5.txt", big5.into_owned()).unwrap();
        assert_eq!(got.kind, "text");
        assert_eq!(got.text.as_deref(), Some("所以市面上支援Big5碼的軟件"));

        let jp = "吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。\
                  何でも薄暗いじめじめした所でニャーニャー泣いていた事だけは記憶している。";
        let (sjis, _, had_errors) = encoding_rs::SHIFT_JIS.encode(jp);
        assert!(!had_errors);
        let got = from_bytes("sjis.txt", sjis.into_owned()).unwrap();
        assert_eq!(got.kind, "text");
        assert_eq!(got.text.as_deref(), Some(jp));
    }

    /// 文档在附件里直接抽成文字，前缀说明来源；大小仍报原文件。
    #[test]
    fn a_pdf_becomes_a_text_attachment_with_a_provenance_prefix() {
        let bytes = crate::document::make_test_pdf(&["Alpha", "Beta"]);
        let size = bytes.len() as u64;
        let got = from_bytes("report.pdf", bytes).unwrap();
        assert_eq!(got.kind, "text");
        assert_eq!(got.size, size);
        let text = got.text.unwrap();
        assert!(
            text.starts_with("【本地解析：report.pdf｜PDF｜共 2 页｜仅文字"),
            "{text}"
        );
        assert!(text.contains("Alpha"), "{text}");
        assert!(!got.truncated);
    }

    /// 深度AI 关着：文本/文档在添加这一步就拒绝，图片照常。
    #[tokio::test]
    async fn text_attachments_are_refused_when_deep_ai_is_off() {
        let store = temp_dir("deep-off");
        let bytes = crate::document::make_test_pdf(&["Alpha"]);
        let e = from_bytes_async("report.pdf".into(), bytes, false, None, &store)
            .await
            .unwrap_err();
        assert!(e.message().contains("深度AI"), "{}", e.message());
        assert!(e.message().contains("只能添加图片"), "{}", e.message());

        let e = from_bytes_async("notes.txt".into(), "你好".as_bytes().to_vec(), false, None, &store)
            .await
            .unwrap_err();
        assert!(e.message().contains("深度AI"), "{}", e.message());
        let _ = std::fs::remove_dir_all(store);
    }

    #[tokio::test]
    async fn images_are_still_allowed_when_deep_ai_is_off() {
        let store = temp_dir("deep-off-image");
        let got = from_bytes_async("shot.png".into(), sample_png(), false, None, &store)
            .await
            .unwrap();
        assert_eq!(got.kind, "image");
        let _ = std::fs::remove_dir_all(store);
    }

    /// 暂时不支持的类型给类型化提示，不落成乱码文本。
    #[test]
    fn an_xlsx_attachment_is_rejected_with_a_typed_message() {
        let e = from_bytes("sheet.xlsx", b"whatever".to_vec()).unwrap_err();
        assert!(e.message().contains("XLSX"), "{}", e.message());
    }

    #[test]
    fn an_image_file_becomes_an_image_attachment_with_thumb() {
        let dir = temp_dir("image");
        let path = dir.join("shot.png");
        std::fs::write(&path, sample_png()).unwrap();
        let got = from_path(path.to_str().unwrap()).unwrap();
        assert_eq!(got.kind, "image");
        assert_eq!((got.width, got.height), (Some(64), Some(40)));
        assert!(got.thumb.as_deref().unwrap().starts_with("data:image/jpeg;base64,"));
        assert!(!got.data.as_deref().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn binary_that_is_neither_image_nor_utf8_is_rejected() {
        let dir = temp_dir("bin");
        let path = dir.join("x.bin");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x01, 0xff]).unwrap();
        let e = from_path(path.to_str().unwrap()).unwrap_err();
        assert!(e.message().contains("不是图片"), "{}", e.message());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pasted_image_base64_round_trips() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(sample_png());
        let got = from_base64("剪贴板.png", &b64).unwrap();
        assert_eq!(got.kind, "image");
        assert_eq!((got.width, got.height), (Some(64), Some(40)));
        assert!(got.data.is_some());
    }

    /// 剪贴板里粘进来的文本文件（没有路径）也要能加上。
    #[test]
    fn pasted_text_base64_becomes_a_text_attachment() {
        let b64 = base64::engine::general_purpose::STANDARD.encode("第一行");
        let got = from_base64("note.txt", &b64).unwrap();
        assert_eq!(got.kind, "text");
        assert_eq!(got.text.as_deref(), Some("第一行"));
    }

    #[test]
    fn prepare_marks_images_as_user_attachments_and_keeps_text() {
        let store = temp_dir("prepare");
        let b64 = base64::engine::general_purpose::STANDARD.encode(sample_png());
        let out = prepare(
            vec![
                AttachmentArg {
                    kind: "image".into(),
                    name: "a.png".into(),
                    size: None,
                    data: Some(b64),
                    text: None,
                    handle: None,
                    truncated: false,
                },
                AttachmentArg {
                    kind: "text".into(),
                    name: "b.txt".into(),
                    size: Some(5),
                    data: None,
                    text: Some("hello".into()),
                    handle: None,
                    truncated: false,
                },
            ],
            &store,
        )
        .unwrap();
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].source, capture::ImageSource::UserAttachment);
        assert_eq!(out.texts.len(), 1);
        assert_eq!(out.texts[0].content, "hello");
        assert!(out.title_seed().unwrap().contains("a.png"));
        let _ = std::fs::remove_dir_all(store);
    }

    #[test]
    fn too_many_attachments_are_rejected() {
        let store = temp_dir("prepare-many");
        let args = (0..=MAX_ATTACHMENTS)
            .map(|i| AttachmentArg {
                kind: "text".into(),
                name: format!("{i}.txt"),
                size: None,
                data: None,
                text: Some("x".into()),
                handle: None,
                truncated: false,
            })
            .collect();
        let e = prepare(args, &store).unwrap_err();
        assert!(e.message().contains("最多带"), "{}", e.message());
        let _ = std::fs::remove_dir_all(store);
    }

    #[test]
    fn long_text_is_truncated_not_silently() {
        let (text, cut) = truncate_chars("字".repeat(MAX_TEXT_CHARS + 10), MAX_TEXT_CHARS);
        assert!(cut);
        assert_eq!(text.chars().count(), MAX_TEXT_CHARS);
        let (text, cut) = truncate_chars("短".into(), MAX_TEXT_CHARS);
        assert!(!cut);
        assert_eq!(text, "短");
    }

    fn sample_wav() -> Vec<u8> {
        let samples: Vec<i16> = vec![0i16; 16_000];
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&32000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[tokio::test]
    async fn a_wav_file_is_staged_and_prepared_as_an_audio_attachment() {
        let dir = temp_dir("audio-src");
        let store = temp_dir("audio-store");
        let path = dir.join("talk.wav");
        std::fs::write(&path, sample_wav()).unwrap();
        let dto = from_path_async(path.to_string_lossy().into_owned(), true, None, &store)
            .await
            .unwrap();
        assert_eq!(dto.kind, "audio");
        assert_eq!(dto.mime, "audio/wav");
        assert_eq!(dto.duration_ms, Some(1000));
        let handle = dto.handle.clone().expect("handle");
        assert!(store.join(format!("{handle}.wav")).is_file());
        let prepared = prepare(
            vec![AttachmentArg {
                kind: "audio".into(),
                name: "talk.wav".into(),
                size: Some(dto.size),
                data: None,
                text: None,
                handle: Some(handle),
                truncated: false,
            }],
            &store,
        )
        .unwrap();
        assert_eq!(prepared.audios.len(), 1);
        let audio = &prepared.audios[0];
        assert_eq!(audio.name, "talk.wav");
        assert_eq!(audio.duration_ms, 1000);
        assert_eq!(audio.sample_rate, 16000);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.bits, 16);
        assert!(audio.format_label.contains("PCM"), "{}", audio.format_label);
        assert_eq!(prepared.title_seed(), Some("talk.wav"));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(store);
    }

    #[tokio::test]
    async fn wav_attachments_are_refused_when_deep_ai_is_off() {
        let store = temp_dir("audio-off");
        let e = from_bytes_async("talk.wav".into(), sample_wav(), false, None, &store)
            .await
            .unwrap_err();
        assert!(e.message().contains("深度AI"), "{}", e.message());
        assert!(e.message().contains("音频附件"), "{}", e.message());
        let _ = std::fs::remove_dir_all(store);
    }

    #[tokio::test]
    async fn non_wav_audio_gets_a_conversion_hint() {
        let store = temp_dir("mp3");
        let mut bytes = vec![0xFF, 0xFB, 0x90, 0x00];
        bytes.extend_from_slice(&[0u8; 64]);
        let e = from_bytes_async("song.mp3".into(), bytes, true, None, &store)
            .await
            .unwrap_err();
        assert!(e.message().contains("WAV"), "{}", e.message());
        assert!(e.message().contains("外部工具"), "{}", e.message());
        let _ = std::fs::remove_dir_all(store);
    }

    #[test]
    fn audio_prepare_requires_a_valid_staged_file() {
        let store = temp_dir("audio-missing");
        let e = prepare(
            vec![AttachmentArg {
                kind: "audio".into(),
                name: "talk.wav".into(),
                size: None,
                data: None,
                text: None,
                handle: Some("no-such-handle".into()),
                truncated: false,
            }],
            &store,
        )
        .unwrap_err();
        assert!(e.message().contains("暂存文件不见了"), "{}", e.message());

        let e = prepare(
            vec![AttachmentArg {
                kind: "audio".into(),
                name: "talk.wav".into(),
                size: None,
                data: None,
                text: None,
                handle: Some("../evil".into()),
                truncated: false,
            }],
            &store,
        )
        .unwrap_err();
        assert!(e.message().contains("引用不对"), "{}", e.message());
        let _ = std::fs::remove_dir_all(store);
    }
}
