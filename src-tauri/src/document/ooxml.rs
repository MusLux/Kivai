//! PPTX / DOCX 的文字抽取：zip 里抽 XML，再只读文字节点。
//!
//! 只认 DrawingML `<a:t>` / WordprocessingML `<w:t>`，不引 calamine/omniparse
//! 那一串重依赖。处理时注意两个坑：
//!
//! - 幻灯片按**数字**排序（slide2 在 slide10 前面，不是按字符串）。
//! - 每张幻灯片的备注按**自己的页号**匹配，不是按排序后的位置。
//!
//! 另外两个 XML 细节：`<a:t/>` 自闭合不能打开「正在读文字」的开关；`&amp;` 这类
//! 预定义实体和 `&#233;` 这类字符引用在 quick-xml 0.42 里是独立的 `GeneralRef`
//! 事件，不处理会丢字。

use super::{push_limited, DocumentError, RawText, MAX_ZIP_ENTRY_BYTES, MAX_ZIP_ENTRIES};
use quick_xml::events::{BytesRef, Event};
use quick_xml::{Reader, XmlVersion};
use std::io::{Cursor, Read};
use tokio_util::sync::CancellationToken;
use zip::ZipArchive;

/// `detect_bytes` 对未知扩展名 ZIP 的探测结论。
pub(crate) enum ZipKind {
    Pptx,
    Docx,
    Xlsx,
    Other,
}

/// 只看条目名，不解压。普通 ZIP 没有这些路径时返回 `Other`。
pub(crate) fn probe_zip(bytes: &[u8]) -> ZipKind {
    let Ok(archive) = ZipArchive::new(Cursor::new(bytes)) else {
        return ZipKind::Other;
    };
    for (idx, name) in archive.file_names().enumerate() {
        if idx >= MAX_ZIP_ENTRIES {
            break;
        }
        let Ok(name) = name else { continue };
        let name = name.as_ref();
        if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
            return ZipKind::Pptx;
        }
        if name == "word/document.xml" {
            return ZipKind::Docx;
        }
        if name == "xl/workbook.xml" {
            return ZipKind::Xlsx;
        }
    }
    ZipKind::Other
}

pub(crate) fn extract_pptx(
    bytes: &[u8],
    budget: Option<usize>,
    cancel: &CancellationToken,
) -> Result<RawText, DocumentError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| DocumentError::Corrupt(format!("PPTX 打不开：{e}")))?;

    // 先只记页号：`file_names` 不急着解压任何条目。
    let mut slide_numbers = Vec::new();
    for (idx, name) in archive.file_names().enumerate() {
        if idx >= MAX_ZIP_ENTRIES {
            break;
        }
        let Ok(name) = name else { continue };
        if let Some(number) = name
            .strip_prefix("ppt/slides/slide")
            .and_then(|rest| rest.strip_suffix(".xml"))
            .and_then(|n| n.parse::<u32>().ok())
        {
            slide_numbers.push(number);
        }
    }
    slide_numbers.sort_unstable();
    slide_numbers.dedup();
    if slide_numbers.is_empty() {
        return Err(DocumentError::Corrupt(
            "PPTX 里没找到幻灯片（ppt/slides/slideN.xml）".to_string(),
        ));
    }

    let total_units = slide_numbers.len();
    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    let mut selected = 0usize;

    for number in &slide_numbers {
        if cancel.is_cancelled() {
            return Err(DocumentError::Cancelled);
        }

        let slide_xml = read_entry(&mut archive, &format!("ppt/slides/slide{number}.xml"))?
            .ok_or_else(|| {
                DocumentError::Corrupt(format!("PPTX 里缺第 {number} 张幻灯片的内容"))
            })?;
        let slide_text = extract_drawingml_text(&slide_xml)
            .map_err(|e| DocumentError::Corrupt(format!("第 {number} 张幻灯片解析失败：{e}")))?;

        // 备注可有可无；备注解析失败不该拖垮整张幻灯片。
        let notes_text = read_entry(
            &mut archive,
            &format!("ppt/notesSlides/notesSlide{number}.xml"),
        )
        .ok()
        .flatten()
        .and_then(|xml| extract_drawingml_text(&xml).ok())
        .unwrap_or_default();

        let mut block = String::new();
        block.push_str(&format!("--- Slide {number} ---\n"));
        block.push_str(&slide_text);
        if !notes_text.is_empty() {
            block.push_str("\n\nSpeaker Notes:\n");
            block.push_str(&notes_text);
        }

        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let keep_going = push_limited(&mut out, &block, budget, &mut chars, &mut truncated);
        selected += 1;
        if !keep_going {
            break;
        }
    }

    Ok(RawText {
        text: out.trim_end().to_string(),
        total_units,
        selected_units: selected,
        truncated,
    })
}

pub(crate) fn extract_docx(
    bytes: &[u8],
    budget: Option<usize>,
    cancel: &CancellationToken,
) -> Result<RawText, DocumentError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| DocumentError::Corrupt(format!("DOCX 打不开：{e}")))?;
    let xml = read_entry(&mut archive, "word/document.xml")?.ok_or_else(|| {
        DocumentError::Corrupt("DOCX 里没找到正文（word/document.xml）".to_string())
    })?;

    if cancel.is_cancelled() {
        return Err(DocumentError::Cancelled);
    }

    let mut sink = Sink::new(budget);
    extract_wordml_text(&xml, &mut sink)
        .map_err(|e| DocumentError::Corrupt(format!("DOCX 正文解析失败：{e}")))?;

    let text = sink.text.trim_end().to_string();
    if text.trim().is_empty() {
        return Err(DocumentError::NoText);
    }

    Ok(RawText {
        text,
        total_units: 1,
        selected_units: 1,
        truncated: sink.truncated,
    })
}

/// 读一个 zip 条目成字符串。条目不存在返回 `Ok(None)`；超过解压上限是错误。
fn read_entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
) -> Result<Option<String>, DocumentError> {
    let file = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => {
            return Err(DocumentError::Corrupt(format!(
                "打不开 {name}：{e}"
            )))
        }
    };
    let mut content = String::new();
    file.take(MAX_ZIP_ENTRY_BYTES + 1)
        .read_to_string(&mut content)
        .map_err(|e| DocumentError::Corrupt(format!("读 {name} 时出错：{e}")))?;
    if content.len() as u64 > MAX_ZIP_ENTRY_BYTES {
        return Err(DocumentError::Corrupt(format!(
            "{name} 解压后超过 {} 上限，像是压缩炸弹，我不读",
            crate::tools::human_size(MAX_ZIP_ENTRY_BYTES)
        )));
    }
    Ok(Some(content))
}

/// DrawingML（PPTX）：`<a:t>` 里的字，一段 `<a:p>` 一行。
fn extract_drawingml_text(xml: &str) -> Result<String, String> {
    // 不 trim 文本：PowerPoint 经常把一个词拆成几个 run，空格本身就是内容。
    let mut reader = Reader::from_str(xml);
    let mut text = String::new();
    let mut in_text_run = false;
    loop {
        match reader.read_event() {
            // `<a:t/>` 是 Empty 事件，不会走到这里；这是故意的。
            Ok(Event::Start(ref e)) if e.local_name().as_ref() == "t" => in_text_run = true,
            Ok(Event::Text(e)) if in_text_run => {
                text.push_str(&e.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(e)) if in_text_run => {
                text.push_str(&resolve_entity(&e)?);
            }
            Ok(Event::End(ref e)) => match e.local_name().as_ref() {
                "t" => in_text_run = false,
                "p" if !text.is_empty() && !text.ends_with('\n') => text.push('\n'),
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(text.trim().to_string())
}

/// WordprocessingML（DOCX）：`<w:t>` 里的字，段落换行，`<w:br/>` 换行，
/// `<w:tab/>` 制表符。表格里的 `<w:p>` 自然覆盖，不用单独处理。
fn extract_wordml_text(xml: &str, sink: &mut Sink) -> Result<(), String> {
    let mut reader = Reader::from_str(xml);
    let mut in_text_run = false;
    loop {
        if sink.stopped {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(ref e)) => match e.local_name().as_ref() {
                "t" => in_text_run = true,
                "br" => sink.push("\n"),
                "tab" => sink.push("\t"),
                _ => {}
            },
            Ok(Event::Text(e)) if in_text_run => {
                sink.push(&e.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(e)) if in_text_run => {
                let resolved = resolve_entity(&e)?;
                sink.push(&resolved);
            }
            Ok(Event::End(ref e)) => match e.local_name().as_ref() {
                "t" => in_text_run = false,
                "p" => {
                    if !sink.text.is_empty() && !sink.text.ends_with('\n') {
                        sink.push("\n");
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(ref e)) => match e.local_name().as_ref() {
                "br" => sink.push("\n"),
                "tab" => sink.push("\t"),
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(())
}

/// `&amp;` / `&#233;` 这类引用在 quick-xml 0.42 里是独立事件。
fn resolve_entity(entity: &BytesRef<'_>) -> Result<String, String> {
    if let Some(ch) = entity
        .resolve_char_ref()
        .map_err(|e| e.to_string())?
    {
        return Ok(ch.to_string());
    }
    let name: &str = entity.as_ref();
    Ok(match quick_xml::escape::resolve_predefined_entity(name) {
        Some(resolved) => resolved.to_string(),
        // 不认识的实体原样留着，别悄悄吞掉。
        None => format!("&{name};"),
    })
}

/// 带字符/字节预算的追加器。预算到了就 `stopped`，解析循环下一轮退出。
struct Sink {
    text: String,
    chars: usize,
    budget: Option<usize>,
    truncated: bool,
    stopped: bool,
}

impl Sink {
    fn new(budget: Option<usize>) -> Self {
        Self {
            text: String::new(),
            chars: 0,
            budget,
            truncated: false,
            stopped: false,
        }
    }

    fn push(&mut self, piece: &str) {
        if self.stopped {
            return;
        }
        if !push_limited(
            &mut self.text,
            piece,
            self.budget,
            &mut self.chars,
            &mut self.truncated,
        ) {
            self.stopped = true;
        }
    }
}

#[cfg(test)]
pub(crate) fn build_test_zip(entries: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write as _;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for (name, content) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never() -> CancellationToken {
        CancellationToken::new()
    }

    fn slide_xml(paragraphs: &[&str]) -> String {
        let body: String = paragraphs
            .iter()
            .map(|p| format!("<a:p><a:r><a:t>{p}</a:t></a:r></a:p>"))
            .collect();
        format!(
            r#"<?xml version="1.0"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody>{body}</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
        )
    }

    fn docx_xml(body: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
        )
    }

    #[test]
    fn slides_are_ordered_numerically_and_notes_match_by_number() {
        let s1 = slide_xml(&["Title", "Body line"]);
        let s2 = slide_xml(&["Second"]);
        let s10 = slide_xml(&["Tenth"]);
        let notes2 = slide_xml(&["A note"]);
        let bytes = build_test_zip(&[
            ("[Content_Types].xml", "<Types/>"),
            ("ppt/slides/slide10.xml", &s10),
            ("ppt/slides/slide1.xml", &s1),
            ("ppt/slides/slide2.xml", &s2),
            ("ppt/notesSlides/notesSlide2.xml", &notes2),
        ]);

        let out = extract_pptx(&bytes, None, &never()).unwrap();
        assert_eq!(out.total_units, 3);
        assert_eq!(
            out.text,
            "--- Slide 1 ---\nTitle\nBody line\n\n--- Slide 2 ---\nSecond\n\nSpeaker Notes:\nA note\n\n--- Slide 10 ---\nTenth"
        );
    }

    #[test]
    fn split_text_runs_join_without_injected_spaces() {
        let slide = r#"<p:sld xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t>Hel</a:t></a:r><a:r><a:t>lo &amp; bye</a:t></a:r></a:p></p:sld>"#;
        let bytes = build_test_zip(&[("ppt/slides/slide1.xml", slide)]);
        let out = extract_pptx(&bytes, None, &never()).unwrap();
        assert_eq!(out.text, "--- Slide 1 ---\nHello & bye");
    }

    #[test]
    fn empty_text_elements_do_not_leak_surrounding_text() {
        let slide = r#"<p:sld xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t/></a:r>stray<a:r><a:t>kept</a:t></a:r></a:p></p:sld>"#;
        let bytes = build_test_zip(&[("ppt/slides/slide1.xml", slide)]);
        let out = extract_pptx(&bytes, None, &never()).unwrap();
        assert_eq!(out.text, "--- Slide 1 ---\nkept");
    }

    #[test]
    fn not_a_zip_is_a_typed_error() {
        let err = extract_pptx(b"plainly not a zip", None, &never()).unwrap_err();
        assert!(matches!(err, DocumentError::Corrupt(_)), "{err:?}");
    }

    #[test]
    fn a_zip_without_slides_is_a_typed_error() {
        let bytes = build_test_zip(&[("[Content_Types].xml", "<Types/>")]);
        let err = extract_pptx(&bytes, None, &never()).unwrap_err();
        assert!(matches!(err, DocumentError::Corrupt(_)), "{err:?}");
    }

    #[test]
    fn pptx_stops_at_the_char_budget() {
        let s1 = slide_xml(&["abcdefghij", "klmnopqrst"]);
        let bytes = build_test_zip(&[
            ("ppt/slides/slide1.xml", &s1),
            ("ppt/slides/slide2.xml", &s1),
        ]);
        let out = extract_pptx(&bytes, Some(10), &never()).unwrap();
        assert!(out.truncated);
        assert!(out.text.chars().count() <= 10 + 20, "{}", out.text);
    }

    #[test]
    fn docx_paragraphs_breaks_tabs_and_entities() {
        let xml = docx_xml(
            r#"<w:p><w:r><w:t>Hello &amp; bye</w:t></w:r><w:r><w:br/></w:r><w:r><w:t>next</w:t></w:r></w:p><w:p><w:r><w:t>a</w:t><w:tab/><w:t>b</w:t></w:r></w:p>"#,
        );
        let bytes = build_test_zip(&[("word/document.xml", &xml)]);
        let out = extract_docx(&bytes, None, &never()).unwrap();
        assert_eq!(out.text, "Hello & bye\nnext\na\tb");
    }

    #[test]
    fn docx_without_text_is_no_text() {
        let xml = docx_xml("<w:p><w:r><w:t></w:t></w:r></w:p>");
        let bytes = build_test_zip(&[("word/document.xml", &xml)]);
        let err = extract_docx(&bytes, None, &never()).unwrap_err();
        assert!(matches!(err, DocumentError::NoText), "{err:?}");
    }

    #[test]
    fn docx_stops_at_the_char_budget() {
        let xml = docx_xml("<w:p><w:r><w:t>abcdefghij</w:t></w:r></w:p>");
        let bytes = build_test_zip(&[("word/document.xml", &xml)]);
        let out = extract_docx(&bytes, Some(4), &never()).unwrap();
        assert!(out.truncated);
        assert_eq!(out.text, "abcd");
    }

    #[test]
    fn probe_finds_each_ooxml_kind() {
        let docx = build_test_zip(&[("word/document.xml", "<w:document/>")]);
        assert!(matches!(probe_zip(&docx), ZipKind::Docx));
        let pptx = build_test_zip(&[("ppt/slides/slide1.xml", "<p:sld/>")]);
        assert!(matches!(probe_zip(&pptx), ZipKind::Pptx));
        let xlsx = build_test_zip(&[("xl/workbook.xml", "<workbook/>")]);
        assert!(matches!(probe_zip(&xlsx), ZipKind::Xlsx));
    }
}
