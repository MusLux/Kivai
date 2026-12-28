//! 本地文本文件的编码识别。
//!
//! 中文 Windows 上 GBK 文件很常见，网上还能遇到 Big5（繁体）和 Shift_JIS /
//! EUC-JP（日文）。以前三处调用各写各的：`kivai_read_file` 只用 UTF-8 lossy，
//! `kivai_grep` 解不开就按 GB18030 硬解，文本附件只认严格 UTF-8。同一份 Big5
//! 字节，读文件看到满屏 `�`，grep 却「成功」解出一堆私用区字符和碰巧成真字的
//! 码位——后者最危险，因为它看起来像正常中文。
//!
//! 这里的顺序是：
//!
//! 1. BOM（UTF-8 / UTF-16）——有 BOM 就以它为准；
//! 2. 严格 UTF-8——能过就一定是 UTF-8，最快也最可靠；
//! 3. [`chardetng`] 猜（Firefox 同款探测器）——只接受 CJK/Unicode 这一组，
//!    避免 windows-1252 把 Big5 抢走；
//! 4. 猜出来的编码解不干净（有坏字节或私用区字符）时，拿候选集逐个解码打分，
//!    取坏字节最少、私用区最少的那个；都解不干净才退回 UTF-8 lossy。
//!
//! `lossy = true` 表示返回的 `text` 里含 U+FFFD（`�`），调用方**必须**把这件事
//! 告诉模型——静默给半截乱码，模型会当成文件里真的写着这些字符。

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, BIG5, EUC_JP, EUC_KR, GBK, SHIFT_JIS};

/// 给探测器看的上限。判别编码不需要整份文件，1 MB 已经绰绰有余；文件可能更大，
/// 但喂更多字节只会拖慢读取。
const DETECT_BYTES: usize = 1024 * 1024;

/// 检测不准时的候选集。顺序不重要：逐个解码打分，不按顺序取第一个。
const CANDIDATES: &[&'static Encoding] = &[BIG5, SHIFT_JIS, GBK, EUC_JP, EUC_KR];

/// 解码结果。
pub struct Decoded {
    /// 转成 UTF-8 的正文。
    pub text: String,
    /// 自动识别出的编码名（如 `"Big5"`）；UTF-8 或解码失败时为 `None`。
    pub encoding: Option<&'static str>,
    /// 有字节无法解码，`text` 里含 U+FFFD（`�`）。
    pub lossy: bool,
}

/// 把一段本地文本字节解成 UTF-8。
pub fn decode(bytes: &[u8]) -> Decoded {
    if bytes.is_empty() {
        return Decoded {
            text: String::new(),
            encoding: None,
            lossy: false,
        };
    }

    // 1. BOM。UTF-8 BOM 不算「换了一种编码」，按 UTF-8 报 None；
    //    UTF-16 是真正的另一种编码，报出来。
    if let Some((enc, bom_len)) = Encoding::for_bom(bytes) {
        let (text, had_errors) = enc.decode_without_bom_handling(&bytes[bom_len..]);
        let encoding = if enc.name() == "UTF-8" {
            None
        } else {
            Some(enc.name())
        };
        return Decoded {
            text: text.into_owned(),
            encoding,
            lossy: had_errors,
        };
    }

    // 2. 严格 UTF-8。合法的 UTF-8 不可能同时是别的编码，直接收。
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Decoded {
            text: text.to_owned(),
            encoding: None,
            lossy: false,
        };
    }

    // 3. 探测器。只认 CJK/Unicode 这一组：chardetng 对纯 Latin 字节可能报
    //    windows-1252，它什么字节都能「解」且从不报错，会把 Big5 文本解成
    //    西文乱码还显得很干净，所以不能让它参与。
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(&bytes[..bytes.len().min(DETECT_BYTES)], true);
    let guessed = detector.guess(None, Utf8Detection::Allow);
    let guessed_supported = is_supported(guessed);

    let (guessed_text, guessed_errors) = guessed.decode_without_bom_handling(bytes);
    let guessed_score = if guessed_supported {
        score(&guessed_text, guessed_errors)
    } else {
        u64::MAX
    };

    // 猜的编码能干净解出来（没有坏字节、没有私用区字符）就信它。
    if guessed_score == 0 {
        return Decoded {
            text: guessed_text.into_owned(),
            encoding: Some(guessed.name()),
            lossy: false,
        };
    }

    // 4. 猜得不准，或解出来一堆 PUA（Big5 被当成 GBK 时的典型表现）：
    //    拿候选集逐个解码打分。平局仍优先探测器——它看过字节频率，
    //    比这里只看「有没有坏字符」更懂。
    let mut best: Option<(u64, &'static Encoding, std::borrow::Cow<'_, str>, bool)> =
        if guessed_supported {
            Some((guessed_score, guessed, guessed_text, guessed_errors))
        } else {
            None
        };
    for &enc in CANDIDATES {
        if std::ptr::eq(enc, guessed) {
            continue;
        }
        let (text, errors) = enc.decode_without_bom_handling(bytes);
        let s = score(&text, errors);
        if best.as_ref().is_none_or(|b| s < b.0) {
            best = Some((s, enc, text, errors));
        }
    }

    match best {
        // 候选里有一个能干净解出来（或只有私用区字符、没有坏字节）。
        Some((_, enc, text, false)) => Decoded {
            text: text.into_owned(),
            encoding: Some(enc.name()),
            lossy: false,
        },
        // 所有候选都有坏字节。这时报哪个编码都不可信，直接给 UTF-8 lossy，
        // 让调用方的提示和「UTF-8 也解不开」这件事对得上。
        Some(_) | None => Decoded {
            text: String::from_utf8_lossy(bytes).into_owned(),
            encoding: None,
            lossy: true,
        },
    }
}

/// 探测器给的结果里，只有 CJK/Unicode 这一组值得信。
fn is_supported(enc: &'static Encoding) -> bool {
    matches!(
        enc.name(),
        "Big5"
            | "Shift_JIS"
            | "GBK"
            | "gb18030"
            | "EUC-JP"
            | "EUC-KR"
            | "UTF-16LE"
            | "UTF-16BE"
    )
}

/// 给一次解码结果打分，越低越可信。
///
/// 坏字节（U+FFFD）和「解出来能过、但明显不对」的私用区字符分开罚：
/// Big5 被 GB18030 硬解时通常没有坏字节，只有一堆 U+E000–U+F8FF 和
/// 碰巧成真字的码位——只按「有没有报错」判断会把它当成解干净了。
fn score(text: &str, had_errors: bool) -> u64 {
    let mut score: u64 = if had_errors { 50_000_000 } else { 0 };
    for ch in text.chars() {
        match ch {
            '\u{FFFD}' => score += 500_000,
            '\u{E000}'..='\u{F8FF}' => score += 50_000,
            c if c.is_control() && !matches!(c, '\n' | '\r' | '\t') => score += 5_000,
            _ => {}
        }
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(text: &str, enc: &'static Encoding) -> Vec<u8> {
        let (bytes, _, had_errors) = enc.encode(text);
        assert!(!had_errors, "「{text}」不能完整编码成 {}", enc.name());
        bytes.into_owned()
    }

    #[test]
    fn plain_utf8_has_no_encoding_marker() {
        let d = decode("中文内容\n".as_bytes());
        assert_eq!(d.text, "中文内容\n");
        assert_eq!(d.encoding, None);
        assert!(!d.lossy);
    }

    #[test]
    fn utf8_bom_is_stripped() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("中文".as_bytes());
        let d = decode(&bytes);
        assert_eq!(d.text, "中文");
        assert_eq!(d.encoding, None);
        assert!(!d.lossy);
    }

    #[test]
    fn utf16_bom_is_decoded() {
        let d = decode(&[0xFF, 0xFE, b'A', 0, b'B', 0]);
        assert_eq!(d.text, "AB");
        assert_eq!(d.encoding, Some("UTF-16LE"));
        assert!(!d.lossy);
    }

    #[test]
    fn gbk_is_decoded() {
        let text = "这是中文 Windows 上最常见的文本编码，简体中文程序默认就会存成它。";
        let d = decode(&encode(text, GBK));
        assert_eq!(d.text, text);
        assert_eq!(d.encoding, Some("GBK"));
        assert!(!d.lossy);
    }

    #[test]
    fn big5_is_decoded() {
        // 报告里第 181 行的原文，带 ASCII 混排——正是 GB18030 硬解会出错的形状。
        let text = "所以市面上支援Big5碼的軟件，大部分都會先把檔案轉成Unicode再處理。";
        let d = decode(&encode(text, BIG5));
        assert_eq!(d.text, text);
        assert_eq!(d.encoding, Some("Big5"));
        assert!(!d.lossy);
        assert!(
            !d.text
                .chars()
                .any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c)),
            "不能解出私用区字符：{}",
            d.text
        );
    }

    #[test]
    fn shift_jis_is_decoded() {
        let text = "吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。\
                    何でも薄暗いじめじめした所でニャーニャー泣いていた事だけは記憶している。";
        let d = decode(&encode(text, SHIFT_JIS));
        assert_eq!(d.text, text);
        assert_eq!(d.encoding, Some("Shift_JIS"));
        assert!(!d.lossy);
    }

    #[test]
    fn hopeless_bytes_are_lossy_and_report_no_encoding() {
        // 单独的 0x81：UTF-8 不合法，各个 CJK 编码都缺后半个字节。
        let d = decode(&[0x81]);
        assert!(d.lossy);
        assert_eq!(d.encoding, None);
        assert!(d.text.contains('\u{FFFD}'));
    }
}
