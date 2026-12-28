//! 文档（PDF / PPTX / DOCX）的本地文字抽取。
//!
//! Kivai 是多协议接入（OpenAI 兼容 / Responses / Ollama / Anthropic），没有
//! Anthropic 那种统一的 `document` 内容通道，所以文档只能在自己这边拆成文字。
//! 附件和 `kivai_read_file` 两个入口共用这一份实现，判据、上限、错误文案都只
//! 有一处：
//!
//! - [`detect_bytes`]：附件在内存里判断（能探测未知 ZIP 里面的条目）。
//! - [`detect_path`]：工具在磁盘上判断（只读前 1 KiB，不为判类型把整个文件读进来）。
//! - [`extract_owned`] / [`extract_path`]：异步入口，大小闸 → 60 秒超时 →
//!   `spawn_blocking`；同步的 [`extract_blocking`] 给测试和附件同步路径用。
//!
//! ## 边界策略
//!
//! 坏文件**永远不进历史**：魔数不对时直接给类型化错误，绝不回落到「当文本读」。
//! 坏 PDF 一旦进了历史，之后每一轮请求都会 400，只能清会话。
//! 大文档在工具路径上要分页（PDF 超过 10 页必须给 `pages`）；附件没有工具可用，
//! 只能全文抽取后按 20 万字截断，并明说截过。
//!
//! ## OCR
//!
//! PDF 的页面如果**完全没有文字层**，调用方可以传一个 [`PageOcr`]：宿主从页面里
//! 取出整页图片，交给当前识别引擎（本机模型或云端视觉模型），结果按页插回原文
//! 并标明「以下由文字识别补出」。每份文档最多识别 [`PDF_OCR_MAX_PAGES`] 页，且
//! 只在开始 OCR 前检查 [`OCR_SOFT_DEADLINE`]（推理/请求本身不可中断，硬顶仍是
//! [`DOC_TIMEOUT`]）。没有识别引擎时行为不变：扫描件给 [`DocumentError::NoText`]，
//! 不猜、不留空。
//!
//! ## 不做的事
//!
//! XLSX、PDF 页面渲染（不用 `rendering` 特性）、旧版 `.doc/.ppt/.xls`。

mod ooxml;
mod pdf;

/// `kivai_read_file` 的测试要造一份真 PDF 走完整链路。
#[cfg(test)]
pub(crate) use pdf::make_test_pdf;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 文字识别的句柄。实现方在 `ocr` 模块（本机模型或云端视觉模型）；这里只
/// 定义文档层需要的最小接口，让解析逻辑不反向依赖识别引擎。
pub trait PageOcr: Send + Sync {
    /// 识别一整张图里的文字。失败给一句人话，调用方会把它写进页标记。
    fn recognize(&self, image: &image::DynamicImage) -> Result<String, String>;
}

/// 一份 PDF 最多自动 OCR 多少页。超过的部分只写跳过标记，不再调用引擎。
pub const PDF_OCR_MAX_PAGES: usize = 10;

/// 开始下一页 OCR 的软截止时间（从整份文档解析开始算）。识别本身不可中断，
/// 这个截止只保证「不会在快超时时再开一页」，硬顶仍是 [`DOC_TIMEOUT`]。
pub const OCR_SOFT_DEADLINE: Duration = Duration::from_secs(40);

/// 工具路径的单次文档上限。附件走 `capture::MAX_FILE_BYTES`（20 MiB），更小。
pub const MAX_DOCUMENT_BYTES: usize = 50 * 1024 * 1024;

/// 解析超时。超时只是「不再等」，阻塞线程未必立刻停——输入上限才是真正的兜底。
pub const DOC_TIMEOUT: Duration = Duration::from_secs(60);

/// 工具栏：PDF 超过这么多页就必须给 `pages`。
pub const PDF_AUTO_PAGES: usize = 10;

/// 一次 `pages` 最多读多少页。
pub const PDF_MAX_PAGES_PER_CALL: usize = 20;

/// 抽取文本的硬上限（字节）。再大对模型也没用，先在这里停住。
pub const MAX_EXTRACTED_BYTES: usize = 4 * 1024 * 1024;

/// 单个 zip 条目解压后的上限，防 zip 炸弹。压缩输入本身已有大小闸。
pub(crate) const MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// 条目枚举上限。正常 OOXML 只有几百个条目，十万已经离谱到像在构造炸弹。
pub(crate) const MAX_ZIP_ENTRIES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    Pdf,
    Pptx,
    Docx,
}

/// 谁在要这份文字。PDF 的「超过 10 页必须给 pages」只对工具生效：
/// 附件落库后原路径就丢了，基础对话又没有工具，分页了模型就再也读不到后面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagePolicy {
    Tool,
    Attachment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detected {
    NotDocument,
    Document(DocumentKind),
    /// 认出来了，但读不了（旧版 Office / XLSX / 魔数不对）。错误本身就是给用户的说明。
    Unsupported(DocumentError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentError {
    /// 调用方在解析前就按这个上限卡过；这里再兜一次。
    TooLarge { size: u64, max: u64 },
    Timeout { secs: u64 },
    /// 阻塞任务 panic（release 是 `panic = "abort"`，生产包里走不到这里）。
    Panic,
    Cancelled,
    EncryptedPdf,
    /// 打不开 / 结构坏了。`detail` 来自解析器，给模型看个大概。
    Corrupt(String),
    /// 抽不到任何文字：扫描件、纯图片 PDF，或者整份文档没有文本层。
    NoText,
    /// 格式本身不支持。文案是完整的句子，调用方只加文件名前缀。
    Unsupported(String),
    /// 扩展名说是文档，内容却不是。`expected` 是应该看到的文件头。
    BadMagic(&'static str),
    NeedsPages { pages: usize },
    BadPageSpec(String),
    Io(String),
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocumentError::TooLarge { size, max } => write!(
                f,
                "有 {}，超过单次解析上限 {}。",
                crate::tools::human_size(*size),
                crate::tools::human_size(*max)
            ),
            DocumentError::Timeout { secs } => write!(
                f,
                "解析超过 {secs} 秒还没完成，先放弃了。文件太大或结构太复杂时，PDF 可以用 pages 分页读；附件请换小一点的。"
            ),
            DocumentError::Panic => f.write_str("解析器内部出错，没能读出内容。"),
            DocumentError::Cancelled => f.write_str("读取被中断了。"),
            DocumentError::EncryptedPdf => {
                f.write_str("是加密的 PDF，没有密码读不出文字。")
            }
            DocumentError::Corrupt(detail) => write!(
                f,
                "读不出来（{detail}），文件可能坏了，或者不是它扩展名说的那种格式。"
            ),
            DocumentError::NoText => f.write_str(
                "里没抽到文字；扫描件或纯图片 PDF 需要 OCR。到「设置 → 模型 → 文字识别/视觉模型」配置本机识别包或云端视觉模型后可以自动识别，也可以先用其他工具转成文字。",
            ),
            DocumentError::Unsupported(message) => f.write_str(message),
            DocumentError::BadMagic(expected) => write!(
                f,
                "的内容不对：没有找到 {expected} 文件头，可能改名了、文件坏了，或者设了打开密码。"
            ),
            DocumentError::NeedsPages { pages } => write!(
                f,
                "有 {pages} 页，超过一次自动读的 {PDF_AUTO_PAGES} 页上限。\
                 用 pages 指定要读的页（如 \"1-5\"），每次最多 {PDF_MAX_PAGES_PER_CALL} 页。"
            ),
            DocumentError::BadPageSpec(detail) => write!(f, "的 pages 写法不对：{detail}。"),
            DocumentError::Io(detail) => write!(f, "读文件时出错：{detail}。"),
        }
    }
}

/// 抽取结果。[`Self::text`] 已去掉 NUL；PDF/PPTX 带 `--- Page N ---` /
/// `--- Slide N ---` 分隔。
#[derive(Debug, Clone)]
pub struct Extraction {
    pub text: String,
    /// 命中字符预算或输出上限。
    pub truncated: bool,
    /// 给模型看的来源说明，例如「PDF｜共 30 页｜仅文字，不含版式/图片」。
    pub note: String,
}

/// 解析的边界。同步和异步入口共用一份，免得两处漂。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: usize,
    pub timeout: Duration,
    /// 附件按字符边抽边停；工具不设字符预算（由渲染层的 256 KB 收口）。
    pub max_chars: Option<usize>,
}

impl Limits {
    /// 附件：输入上限跟着 `capture` 走，输出按 `MAX_TEXT_CHARS` 截断。
    pub const ATTACHMENT: Limits = Limits {
        max_bytes: crate::capture::MAX_FILE_BYTES as usize,
        timeout: DOC_TIMEOUT,
        max_chars: Some(crate::attachment::MAX_TEXT_CHARS),
    };

    /// 工具：`kivai_read_file` 自己有 256 KB 输出预算和 from_line 续读。
    pub const TOOL: Limits = Limits {
        max_bytes: MAX_DOCUMENT_BYTES,
        timeout: DOC_TIMEOUT,
        max_chars: None,
    };
}

/// 抽取过程中各格式共用的中间结果。
#[derive(Debug)]
pub(crate) struct RawText {
    pub text: String,
    pub total_units: usize,
    pub selected_units: usize,
    pub truncated: bool,
}

/// 附件路径：字节已经在内存里，未知扩展名可以打开 zip 看条目。
pub fn detect_bytes(name: &str, bytes: &[u8]) -> Detected {
    let ext = extension_of(name);
    let head = &bytes[..bytes.len().min(1024)];

    if has_pdf_magic(head) {
        return Detected::Document(DocumentKind::Pdf);
    }

    if head.starts_with(b"PK\x03\x04") {
        if let Some(detected) = ooxml_ext(&ext) {
            return detected;
        }
        match ooxml::probe_zip(bytes) {
            ooxml::ZipKind::Pptx => return Detected::Document(DocumentKind::Pptx),
            ooxml::ZipKind::Docx => return Detected::Document(DocumentKind::Docx),
            ooxml::ZipKind::Xlsx => {
                return Detected::Unsupported(DocumentError::Unsupported(xlsx_message()))
            }
            ooxml::ZipKind::Other => {}
        }
    }

    // 到这里还没认出来：扩展名如果声称是文档，就是魔数不对。**不回落**到
    // 文本/二进制路径——坏文件在这里断掉，不会进历史。
    match ext.as_deref() {
        Some("pdf") => Detected::Unsupported(DocumentError::BadMagic("PDF（%PDF-）")),
        Some("docx" | "pptx") => {
            Detected::Unsupported(DocumentError::BadMagic("ZIP（Office 2007+）"))
        }
        Some("xlsx" | "xlsm" | "docm" | "pptm") => {
            Detected::Unsupported(DocumentError::Unsupported(xlsx_message()))
        }
        Some("doc" | "ppt" | "xls") => {
            Detected::Unsupported(DocumentError::Unsupported(old_office_message()))
        }
        _ => {
            if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
                Detected::Unsupported(DocumentError::Unsupported(old_office_message()))
            } else {
                Detected::NotDocument
            }
        }
    }
}

/// 工具路径：只读前 1 KiB。**不探测未知 ZIP 的条目**——那需要把整个文件读进来，
/// 而这里还没有过大小闸。
pub fn detect_path(path: &Path) -> std::io::Result<Detected> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let mut file = std::fs::File::open(path)?;
    let mut head = [0u8; 1024];
    let n = file.read(&mut head)?;
    let head = &head[..n];

    if has_pdf_magic(head) {
        return Ok(Detected::Document(DocumentKind::Pdf));
    }

    if head.starts_with(b"PK\x03\x04") {
        if let Some(detected) = ooxml_ext(&ext) {
            return Ok(detected);
        }
        // 未知扩展名的 ZIP 不探测条目：按普通二进制走，交给后面的 NUL 检查拒绝。
        return Ok(Detected::NotDocument);
    }

    Ok(match ext.as_deref() {
        Some("pdf") => Detected::Unsupported(DocumentError::BadMagic("PDF（%PDF-）")),
        Some("docx" | "pptx") => {
            Detected::Unsupported(DocumentError::BadMagic("ZIP（Office 2007+）"))
        }
        Some("xlsx" | "xlsm" | "docm" | "pptm") => {
            Detected::Unsupported(DocumentError::Unsupported(xlsx_message()))
        }
        Some("doc" | "ppt" | "xls") => {
            Detected::Unsupported(DocumentError::Unsupported(old_office_message()))
        }
        _ if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) => {
            Detected::Unsupported(DocumentError::Unsupported(old_office_message()))
        }
        _ => Detected::NotDocument,
    })
}

/// ZIP 魔数 + 已知扩展名 → 结论。`None` 表示扩展名没说是哪种 OOXML。
fn ooxml_ext(ext: &Option<String>) -> Option<Detected> {
    match ext.as_deref() {
        Some("pptx") => Some(Detected::Document(DocumentKind::Pptx)),
        Some("docx") => Some(Detected::Document(DocumentKind::Docx)),
        Some("xlsx" | "xlsm" | "docm" | "pptm") => {
            Some(Detected::Unsupported(DocumentError::Unsupported(xlsx_message())))
        }
        _ => None,
    }
}

fn xlsx_message() -> String {
    "暂不支持解析 XLSX 表格。先用 Excel 把它另存为 CSV，再添加或读取。".to_string()
}

fn old_office_message() -> String {
    "暂不支持旧版 .doc/.ppt/.xls，或者这个文档设了打开密码。\
     用 Office 另存为 .docx/.pptx（并去掉密码）再试。"
        .to_string()
}

fn has_pdf_magic(head: &[u8]) -> bool {
    head.windows(5).any(|w| w == b"%PDF-")
}

fn extension_of(name: &str) -> Option<String> {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
}

/// 附件路径的异步入口：字节已在内存里。
pub async fn extract_owned(
    bytes: Vec<u8>,
    kind: DocumentKind,
    pages: Option<String>,
    policy: PagePolicy,
    limits: Limits,
    cancel: CancellationToken,
    ocr: Option<Arc<dyn PageOcr>>,
) -> Result<Extraction, DocumentError> {
    let timeout = limits.timeout;
    let max_bytes = limits.max_bytes as u64;
    if bytes.len() as u64 > max_bytes {
        return Err(DocumentError::TooLarge {
            size: bytes.len() as u64,
            max: max_bytes,
        });
    }

    let task = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            extract_blocking(
                bytes,
                kind,
                pages,
                policy,
                limits,
                &cancel,
                ocr.as_deref(),
            )
        }))
    });
    await_task(task, timeout).await
}

/// 工具路径的异步入口：磁盘上的一个文件。
pub async fn extract_path(
    path: PathBuf,
    kind: DocumentKind,
    pages: Option<String>,
    policy: PagePolicy,
    limits: Limits,
    cancel: CancellationToken,
    ocr: Option<Arc<dyn PageOcr>>,
) -> Result<Extraction, DocumentError> {
    let meta = std::fs::metadata(&path).map_err(|e| DocumentError::Io(e.to_string()))?;
    let max_bytes = limits.max_bytes as u64;
    if meta.len() > max_bytes {
        return Err(DocumentError::TooLarge {
            size: meta.len(),
            max: max_bytes,
        });
    }

    let timeout = limits.timeout;
    let task = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let bytes = std::fs::read(&path).map_err(|e| DocumentError::Io(e.to_string()))?;
            if bytes.len() as u64 > max_bytes {
                return Err(DocumentError::TooLarge {
                    size: bytes.len() as u64,
                    max: max_bytes,
                });
            }
            extract_blocking(
                bytes,
                kind,
                pages,
                policy,
                limits,
                &cancel,
                ocr.as_deref(),
            )
        }))
    });
    await_task(task, timeout).await
}

/// 同步完成真正的解析。附件同步版（测试）和阻塞任务都走这里。
pub(crate) fn extract_blocking(
    bytes: Vec<u8>,
    kind: DocumentKind,
    pages: Option<String>,
    policy: PagePolicy,
    limits: Limits,
    cancel: &CancellationToken,
    ocr: Option<&dyn PageOcr>,
) -> Result<Extraction, DocumentError> {
    if bytes.len() > limits.max_bytes {
        return Err(DocumentError::TooLarge {
            size: bytes.len() as u64,
            max: limits.max_bytes as u64,
        });
    }
    if cancel.is_cancelled() {
        return Err(DocumentError::Cancelled);
    }
    if pages.is_some() && kind != DocumentKind::Pdf {
        return Err(DocumentError::BadPageSpec(
            "pages 只对 PDF 有效，PPTX/DOCX 一次给出全部文字".to_string(),
        ));
    }

    let raw = match kind {
        DocumentKind::Pdf => {
            pdf::extract(bytes, pages.as_deref(), policy, limits.max_chars, cancel, ocr)?
        }
        DocumentKind::Pptx => ooxml::extract_pptx(&bytes, limits.max_chars, cancel)?,
        DocumentKind::Docx => ooxml::extract_docx(&bytes, limits.max_chars, cancel)?,
    };
    let note = note_for(kind, raw.total_units, raw.selected_units, raw.truncated);
    Ok(Extraction {
        text: raw.text,
        truncated: raw.truncated,
        note,
    })
}

fn note_for(kind: DocumentKind, total: usize, selected: usize, truncated: bool) -> String {
    let mut note = match kind {
        DocumentKind::Pdf if selected < total => format!(
            "PDF｜共 {total} 页，这次只解析了 {selected} 页｜仅文字，不含版式/图片"
        ),
        DocumentKind::Pdf => {
            format!("PDF｜共 {total} 页｜仅文字，不含版式/图片")
        }
        DocumentKind::Pptx => {
            format!("PPTX｜共 {total} 张幻灯片｜仅文字和演讲者备注，不含图片/图表")
        }
        DocumentKind::Docx => "DOCX｜仅文字，不含版式/图片/页眉页脚".to_string(),
    };
    if truncated {
        note.push_str("｜内容太长，只解析了前面一部分");
    }
    note
}

/// `spawn_blocking` 套 `timeout` 之后的三层结果压平：超时、join 失败、panic、正常。
async fn await_task(
    task: tokio::task::JoinHandle<
        Result<Result<Extraction, DocumentError>, Box<dyn std::any::Any + Send>>,
    >,
    timeout: Duration,
) -> Result<Extraction, DocumentError> {
    match tokio::time::timeout(timeout, task).await {
        Err(_) => Err(DocumentError::Timeout {
            secs: timeout.as_secs(),
        }),
        Ok(Err(_join)) => Err(DocumentError::Panic),
        Ok(Ok(Err(_panic))) => Err(DocumentError::Panic),
        Ok(Ok(Ok(result))) => result,
    }
}

/// 把一段文字追加进输出，同时守住字符预算和字节硬上限。返回 `false` 表示
/// 已经截断、调用方应当停下。
///
/// 计数由调用方携带（`chars`），避免每页都重新数一遍整段文字。
pub(crate) fn push_limited(
    out: &mut String,
    piece: &str,
    budget: Option<usize>,
    chars: &mut usize,
    truncated: &mut bool,
) -> bool {
    let mut allowed_chars = piece.chars().count();
    let mut stop = false;
    if let Some(remaining) = budget.map(|b| b.saturating_sub(*chars)) {
        if allowed_chars > remaining {
            allowed_chars = remaining;
            stop = true;
        }
    }

    let bytes_left = MAX_EXTRACTED_BYTES.saturating_sub(out.len());
    let mut pushed = 0usize;
    let mut used_bytes = 0usize;
    for ch in piece.chars().take(allowed_chars) {
        if used_bytes + ch.len_utf8() > bytes_left {
            stop = true;
            break;
        }
        out.push(ch);
        used_bytes += ch.len_utf8();
        pushed += 1;
    }
    *chars += pushed;
    if stop {
        *truncated = true;
    }
    !stop
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_pdf_by_magic_regardless_of_name() {
        assert!(matches!(
            detect_bytes("x.bin", b"%PDF-1.7\n..."),
            Detected::Document(DocumentKind::Pdf)
        ));
    }

    #[test]
    fn a_pdf_name_without_magic_is_a_typed_error() {
        match detect_bytes("x.pdf", b"just text") {
            Detected::Unsupported(DocumentError::BadMagic(_)) => {}
            other => panic!("expected BadMagic, got {other:?}"),
        }
    }

    #[test]
    fn an_xlsx_name_is_reported_as_unsupported_before_zip_probing() {
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&[0u8; 64]);
        match detect_bytes("a.xlsx", &zip) {
            Detected::Unsupported(DocumentError::Unsupported(m)) => assert!(m.contains("XLSX")),
            other => panic!("expected unsupported xlsx, got {other:?}"),
        }
    }

    #[test]
    fn an_ooxml_zip_without_a_known_extension_is_probed() {
        let bytes = ooxml::build_test_zip(&[(
            "word/document.xml",
            r#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>hi</w:t></w:r></w:p></w:body></w:document>"#,
        )]);
        assert!(matches!(
            detect_bytes("pasted-file", &bytes),
            Detected::Document(DocumentKind::Docx)
        ));
    }

    #[test]
    fn old_office_magic_is_unsupported() {
        match detect_bytes("a.dat", &[0xD0, 0xCF, 0x11, 0xE0, 0, 0]) {
            Detected::Unsupported(DocumentError::Unsupported(m)) => assert!(m.contains("旧版")),
            other => panic!("expected unsupported, got {other:?}"),
        }
    }

    #[test]
    fn text_is_not_a_document() {
        assert!(matches!(detect_bytes("a.txt", b"hello"), Detected::NotDocument));
    }

    #[test]
    fn push_limited_stops_at_the_char_budget() {
        let mut out = String::new();
        let mut chars = 0;
        let mut cut = false;
        assert!(push_limited(&mut out, "abcd", Some(4), &mut chars, &mut cut));
        assert!(!push_limited(&mut out, "ef", Some(4), &mut chars, &mut cut));
        assert_eq!(out, "abcd");
        assert!(cut);
        assert_eq!(chars, 4);
    }
}
