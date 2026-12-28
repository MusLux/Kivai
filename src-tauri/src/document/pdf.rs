//! PDF 的文字层抽取（`pdf_oxide`，不开 `rendering` 特性）。
//!
//! 用 `to_plain_text`、关掉 `extract_tables`：pdf_oxide 的表格抽取未完成，
//! 开着会把表格 span 排除后重排，造成重复行/列碎片；关掉后表格文字按普通
//! span 参与块装配，同一行的单元格能回到一起。`to_plain_text` 同时保留
//! 双栏/文本流的块顺序，比按视觉行聚合更稳。
//!
//! 已知上限：行内公式的独立字形（如根号）按几何位置拼行时，可能落进相邻
//! 句子（Transformer 论文 p4/p5 各一处）；按 span 顺序的 `extract_text`
//! 不会错位，但会把表格列里的数字拆到另一块。两块都占全做不到，选择表格
//! 优先。要公式原样，只能以后走页面渲染。
//!
//! 抽的是页面里的文字流，不是渲染。没有文字层的页可以交给调用方传进来的
//! [`PageOcr`]：取页面里覆盖整页的那张图，识别后按页插回；没有识别引擎时
//! 仍是 [`DocumentError::NoText`]。页面渲染（`rendering` 特性）仍然不开。
//!
//! 页范围的写法：`"1-5"`、`"3"`、`"10-"`、逗号组合，1 起、去重排序、
//! 一次最多 [`PDF_MAX_PAGES_PER_CALL`] 页。超过 [`PDF_AUTO_PAGES`] 页时工具路径
//! 必须显式给 `pages`——附件路径不设这个闸，见 [`PagePolicy`]。

use super::{
    push_limited, DocumentError, PageOcr, PagePolicy, RawText, OCR_SOFT_DEADLINE,
    PDF_AUTO_PAGES, PDF_MAX_PAGES_PER_CALL, PDF_OCR_MAX_PAGES,
};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// 解析页范围（1 起），返回排序去重后的 0 起下标。
pub fn parse_page_range(spec: &str, page_count: usize) -> Result<Vec<usize>, DocumentError> {
    let mut pages = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start
                .trim()
                .parse()
                .map_err(|_| DocumentError::BadPageSpec(format!("「{}」不是页码", start.trim())))?;
            let end = if end.trim().is_empty() {
                page_count
            } else {
                end.trim().parse().map_err(|_| {
                    DocumentError::BadPageSpec(format!("「{}」不是页码", end.trim()))
                })?
            };
            if start < 1 || start > page_count {
                return Err(DocumentError::BadPageSpec(format!(
                    "页码 {start} 超出范围（这个文档共 {page_count} 页）"
                )));
            }
            if start > end {
                return Err(DocumentError::BadPageSpec(format!(
                    "{start}-{end} 是倒着的（开始页不能大于结束页）"
                )));
            }
            let end = end.min(page_count);
            for p in start..=end {
                pages.push(p - 1);
            }
        } else {
            let p: usize = part
                .parse()
                .map_err(|_| DocumentError::BadPageSpec(format!("「{part}」不是页码")))?;
            if p < 1 || p > page_count {
                return Err(DocumentError::BadPageSpec(format!(
                    "页码 {p} 超出范围（这个文档共 {page_count} 页）"
                )));
            }
            pages.push(p - 1);
        }
    }
    pages.sort_unstable();
    pages.dedup();
    if pages.len() > PDF_MAX_PAGES_PER_CALL {
        return Err(DocumentError::BadPageSpec(format!(
            "一次最多 {PDF_MAX_PAGES_PER_CALL} 页，这次要了 {} 页",
            pages.len()
        )));
    }
    if pages.is_empty() {
        return Err(DocumentError::BadPageSpec("没给任何页码".to_string()));
    }
    Ok(pages)
}

pub(crate) fn extract(
    bytes: Vec<u8>,
    pages_spec: Option<&str>,
    policy: PagePolicy,
    max_chars: Option<usize>,
    cancel: &CancellationToken,
    ocr: Option<&dyn PageOcr>,
) -> Result<RawText, DocumentError> {
    // 加密的 PDF 打不开时，靠这个提示把「坏了」和「没密码」分开。
    let encrypted_hint = contains_encrypt(&bytes);

    let doc = pdf_oxide::PdfDocument::from_bytes(bytes)
        .map_err(|e| open_error(&e, encrypted_hint))?;
    let page_count = doc
        .page_count()
        .map_err(|e| open_error(&e, encrypted_hint))?;
    if page_count == 0 {
        return Err(DocumentError::Corrupt("这个 PDF 里没有页".to_string()));
    }

    let page_indices: Vec<usize> = match pages_spec {
        Some(spec) => parse_page_range(spec, page_count)?,
        None => {
            if policy == PagePolicy::Tool && page_count > PDF_AUTO_PAGES {
                return Err(DocumentError::NeedsPages { pages: page_count });
            }
            (0..page_count).collect()
        }
    };

    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    let mut any_text = false;
    let mut selected = 0usize;
    let started = Instant::now();
    let mut ocr_pages = 0usize;

    for &page_idx in &page_indices {
        if cancel.is_cancelled() {
            return Err(DocumentError::Cancelled);
        }
        if !out.is_empty() {
            out.push('\n');
        }
        // 抬头的分隔行不进字符预算：它很短，但每页都要有，模型才能说清是哪一页。
        out.push_str(&format!("--- Page {} ---\n", page_idx + 1));

        match extract_page_text(&doc, page_idx) {
            Ok(page_text) => {
                let page_text = page_text.replace('\0', "");
                let piece = if page_text.trim().is_empty() {
                    match ocr {
                        Some(engine) => {
                            let (text, recognized) = recognize_page(
                                &doc,
                                page_idx,
                                engine,
                                &mut ocr_pages,
                                started,
                                cancel,
                            );
                            if recognized {
                                any_text = true;
                            }
                            if text.is_empty() {
                                "\n".to_string()
                            } else {
                                format!(
                                    "（本页没有文字层，以下由文字识别补出）\n{text}\n"
                                )
                            }
                        }
                        None => "\n".to_string(),
                    }
                } else {
                    any_text = true;
                    format!("{page_text}\n")
                };
                if !push_limited(&mut out, &piece, max_chars, &mut chars, &mut truncated) {
                    selected += 1;
                    break;
                }
            }
            Err(e) => {
                // 单页失败不该让整份文档作废：其他页的文字还是有用的。
                // 加密是例外——再翻页也只会同样失败，直接说清楚。
                if matches!(e, pdf_oxide::Error::EncryptedPdf) {
                    return Err(DocumentError::EncryptedPdf);
                }
                out.push_str(&format!("[第 {} 页提取失败：{e}]\n", page_idx + 1));
            }
        }
        selected += 1;
    }

    if !any_text {
        return Err(DocumentError::NoText);
    }

    Ok(RawText {
        text: out.trim_end().to_string(),
        total_units: page_count,
        selected_units: selected,
        truncated,
    })
}

/// 抽一页文字：关掉表格重排，用块装配的纯文本。
///
/// `extract_text` 默认开 `extract_tables`，但 pdf_oxide 的表格抽取未完成：
/// 它会把表格 span 排除后重排，造成重复行、列碎片。关掉后表格文字留在普通
/// span 里，`to_plain_text` 的块装配还能把同一行的单元格放回一起，也不会像
/// 按视觉行聚合那样把重叠的文本流/并排栏揉成一串。
fn extract_page_text(
    doc: &pdf_oxide::PdfDocument,
    page_idx: usize,
) -> Result<String, pdf_oxide::Error> {
    let options = pdf_oxide::converters::ConversionOptions {
        extract_tables: false,
        ..Default::default()
    };
    let text = doc.to_plain_text(page_idx, &options)?;
    // 旧 `extract_text` 页尾不带换行；调用方统一补一个。`to_plain_text`
    // 会带尾换行，这里抹掉，保持页标记/行号的既有布局。
    Ok(text.trim_end().to_string())
}

/// 整页没有文字层时的 OCR 分支。返回 `(要写进页里的文字, 是否算抽到了文字)`。
///
/// 所有失败都变成一句页内标记：一页识别不了不该让整份文档作废，模型也要能
/// 从文字里看见「这一页为什么没有内容」。
fn recognize_page(
    doc: &pdf_oxide::PdfDocument,
    page_idx: usize,
    engine: &dyn PageOcr,
    ocr_pages: &mut usize,
    started: Instant,
    cancel: &CancellationToken,
) -> (String, bool) {
    if *ocr_pages >= PDF_OCR_MAX_PAGES {
        return (
            format!(
                "[本页没有文字层；每份文档最多自动识别 {PDF_OCR_MAX_PAGES} 页，这一页跳过了。]"
            ),
            false,
        );
    }
    if started.elapsed() >= OCR_SOFT_DEADLINE {
        return (
            "[本页没有文字层；识别已接近本次解析的时间上限，这一页跳过了。]".to_string(),
            false,
        );
    }
    if cancel.is_cancelled() {
        return (String::new(), false);
    }

    let image = match full_page_image(doc, page_idx) {
        Ok(Some(image)) => image,
        Ok(None) => {
            return (
                "[本页没有文字层，也没找到覆盖整页的图片（可能是矢量扫描），无法识别。]"
                    .to_string(),
                false,
            )
        }
        Err(e) => {
            return (
                format!("[本页没有文字层；读取页面图片失败：{e}]"),
                false,
            )
        }
    };
    if cancel.is_cancelled() {
        return (String::new(), false);
    }
    *ocr_pages += 1;
    match engine.recognize(&image) {
        Ok(text) => {
            let text = text.trim().to_string();
            if text.is_empty() {
                ("[本页没有文字层；文字识别没有读到文字。]".to_string(), false)
            } else {
                (text, true)
            }
        }
        Err(e) => (format!("[本页没有文字层；文字识别失败：{e}]"), false),
    }
}

/// 从页面资源里挑出覆盖整页的那张图。
///
/// 只认 bbox 覆盖页面面积 80% 以上的图片：扫描件通常就是一张整页图；带插图
/// 的文字页即使某页文字层坏了，也不会把一张小图当成正文。多张图拼起来的
/// 矢量扫描这一版不处理，返回 `None`，由调用方写跳过标记。
fn full_page_image(
    doc: &pdf_oxide::PdfDocument,
    page_idx: usize,
) -> Result<Option<image::DynamicImage>, String> {
    let (x0, y0, x1, y1) = doc
        .get_page_media_box(page_idx)
        .map_err(|e| e.to_string())?;
    let page_area = ((x1 - x0) * (y1 - y0)).abs();
    if !page_area.is_finite() || page_area <= 1.0 {
        return Ok(None);
    }

    let images = doc.extract_images(page_idx).map_err(|e| e.to_string())?;
    let best = images
        .iter()
        .enumerate()
        .filter_map(|(index, image)| {
            let bbox = image.bbox()?;
            let area = (bbox.width * bbox.height).abs();
            (area >= page_area * 0.8).then_some((index, area))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let Some((index, _)) = best else {
        return Ok(None);
    };
    let image = images
        .into_iter()
        .nth(index)
        .expect("索引来自同一张表");
    if image.width() as u64 * image.height() as u64 > 50_000_000 {
        return Err(format!(
            "整页图片有 {}×{} 像素，太大",
            image.width(),
            image.height()
        ));
    }
    image.to_dynamic_image().map(Some).map_err(|e| e.to_string())
}

fn open_error(e: &pdf_oxide::Error, encrypted_hint: bool) -> DocumentError {
    if matches!(e, pdf_oxide::Error::EncryptedPdf) || encrypted_hint {
        DocumentError::EncryptedPdf
    } else {
        DocumentError::Corrupt(e.to_string())
    }
}

/// `/Encrypt` 只看前 256 KiB：trailer 一定在文件头或文件尾附近，但文件尾要
/// 整份读进来才能定位；这里只用来在打不开时区分「加密」和「损坏」。
fn contains_encrypt(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(256 * 1024)];
    head.windows(b"/Encrypt".len())
        .any(|w| w == b"/Encrypt")
}

/// 测试用的最小多页 PDF。
#[cfg(test)]
pub(crate) fn make_test_pdf(page_texts: &[&str]) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = Vec::new();

    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    let page_count = page_texts.len();
    let kids: Vec<String> = (0..page_count)
        .map(|i| format!("{} 0 R", 3 + i * 3))
        .collect();
    offsets.push(pdf.len());
    let pages_obj = format!(
        "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
        kids.join(" "),
        page_count
    );
    pdf.extend_from_slice(pages_obj.as_bytes());

    for (i, text) in page_texts.iter().enumerate() {
        let page_obj = 3 + i * 3;
        let content_obj = 4 + i * 3;
        let font_obj = 5 + i * 3;

        let stream_content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        let stream_len = stream_content.len();

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{page_obj} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Contents {content_obj} 0 R /Resources << /Font << /F1 {font_obj} 0 R >> >> >>\nendobj\n"
            )
            .as_bytes(),
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{content_obj} 0 obj\n<< /Length {stream_len} >>\nstream\n{stream_content}\nendstream\nendobj\n"
            )
            .as_bytes(),
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{font_obj} 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n"
            )
            .as_bytes(),
        );
    }

    let xref_offset = pdf.len();
    let total_objects = 2 + page_count * 3 + 1;
    pdf.extend_from_slice(format!("xref\n0 {total_objects}\n").as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }

    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            total_objects, xref_offset
        )
        .as_bytes(),
    );

    pdf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never() -> CancellationToken {
        CancellationToken::new()
    }

    #[test]
    fn page_range_parses_ranges_singles_and_open_ends() {
        assert_eq!(parse_page_range("1-3", 10).unwrap(), vec![0, 1, 2]);
        assert_eq!(parse_page_range("2", 10).unwrap(), vec![1]);
        assert_eq!(parse_page_range("9-", 10).unwrap(), vec![8, 9]);
        assert_eq!(parse_page_range("5,1-2,5", 10).unwrap(), vec![0, 1, 4]);
    }

    #[test]
    fn page_range_rejects_out_of_range_and_reversed_and_too_many() {
        assert!(parse_page_range("11", 10).is_err());
        assert!(parse_page_range("5-3", 10).is_err());
        assert!(parse_page_range("", 10).is_err());
        assert!(parse_page_range("1-21", 30).is_err());
    }

    #[test]
    fn extracts_every_page_of_a_small_pdf() {
        let pdf = make_test_pdf(&["Alpha", "Beta"]);
        let out = extract(pdf, None, PagePolicy::Attachment, None, &never(), None).unwrap();
        assert_eq!(out.total_units, 2);
        assert!(out.text.contains("--- Page 1 ---"));
        assert!(out.text.contains("Alpha"));
        assert!(out.text.contains("Beta"));
        assert!(!out.truncated);
    }

    #[test]
    fn a_specific_page_is_the_only_one_extracted() {
        let pdf = make_test_pdf(&["First", "Second", "Third"]);
        let out = extract(pdf, Some("2"), PagePolicy::Tool, None, &never(), None).unwrap();
        assert_eq!(out.selected_units, 1);
        assert!(out.text.contains("Second"));
        assert!(!out.text.contains("First"));
    }

    #[test]
    fn tool_policy_refuses_more_than_ten_pages_without_a_range() {
        let texts: Vec<String> = (0..11).map(|i| format!("Page {i}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let pdf = make_test_pdf(&refs);
        match extract(pdf, None, PagePolicy::Tool, None, &never(), None) {
            Err(DocumentError::NeedsPages { pages }) => assert_eq!(pages, 11),
            other => panic!("expected NeedsPages, got {other:?}"),
        }
    }

    #[test]
    fn attachment_policy_reads_past_ten_pages_but_stops_at_the_char_budget() {
        let texts: Vec<String> = (0..15).map(|i| format!("Page {i}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let pdf = make_test_pdf(&refs);
        let out = extract(pdf, None, PagePolicy::Attachment, Some(20), &never(), None).unwrap();
        assert!(out.truncated);
        assert!(out.text.chars().count() <= 20 + 100, "{}", out.text);
    }

    #[test]
    fn a_corrupt_pdf_is_a_typed_error() {
        let err = extract(b"not a pdf".to_vec(), None, PagePolicy::Tool, None, &never(), None).unwrap_err();
        assert!(matches!(err, DocumentError::Corrupt(_)), "{err:?}");
    }

    #[test]
    fn cancellation_stops_between_pages() {
        let pdf = make_test_pdf(&["A", "B"]);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = extract(pdf, None, PagePolicy::Attachment, None, &cancel, None).unwrap_err();
        assert!(matches!(err, DocumentError::Cancelled), "{err:?}");
    }
}
