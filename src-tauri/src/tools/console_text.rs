//! 控制台输出的编码兜底。
//!
//! 中文 Windows 的控制台程序（`where`、`bun`、`pip`、编译器…）大多按系统代码页
//! 写字节，简体中文就是 GBK/GB18030。按 UTF-8 硬解会换来一串 `�`，模型会以为
//! 那个程序吐了乱码，转头去查程序本身的问题——而真相只是「字节是对的，我们读
//! 回来的方式对不上」。
//!
//! 所以顺序是：UTF-8 → GB18030（GBK 的超集）→ lossy。前两步都成立时给原文；
//! 只有两边都解不干净（多半真是二进制，或者别的小字符集）才用 `�` 标出来。

/// 一段控制台字节是怎么解出来的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decode {
    /// 本来就是合法 UTF-8。
    Utf8,
    /// 不是合法 UTF-8，但按 GB18030 解干净了（中文 Windows 的 GBK 输出最常见）。
    Gbk,
    /// GB18030 也解不干净，文本里有 `�`。
    Lossy,
}

impl Decode {
    /// 两条流（stdout / stderr）合并成一条说明时，取「坏得更多」的那个。
    pub fn combine(self, other: Decode) -> Decode {
        match (self, other) {
            (Decode::Lossy, _) | (_, Decode::Lossy) => Decode::Lossy,
            (Decode::Gbk, _) | (_, Decode::Gbk) => Decode::Gbk,
            _ => Decode::Utf8,
        }
    }
}

/// 解一段控制台字节。返回（文本, 用的哪种方式）。
pub fn decode(bytes: &[u8]) -> (String, Decode) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_string(), Decode::Utf8),
        Err(_) => {
            // `encoding_rs::GBK` 就是 GB18030 解码器（GBK 是它的子集）。
            let (text, had_errors) = encoding_rs::GBK.decode_without_bom_handling(bytes);
            if had_errors {
                (String::from_utf8_lossy(bytes).into_owned(), Decode::Lossy)
            } else {
                (text.into_owned(), Decode::Gbk)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_passes_through_untouched() {
        let (text, kind) = decode("中文 abc".as_bytes());
        assert_eq!(text, "中文 abc");
        assert_eq!(kind, Decode::Utf8);
    }

    /// 中文 Windows 控制台最常见的形状：`where mmdc` 没找到时写的是 GBK。
    /// 以前这里会变成一串 `�`，模型就以为程序坏了。
    #[test]
    fn gbk_console_output_is_decoded_instead_of_garbled() {
        let (bytes, _, _) = encoding_rs::GBK.encode("信息: 用提供的模式无法找到文件。");
        let (text, kind) = decode(&bytes);
        assert_eq!(kind, Decode::Gbk);
        assert_eq!(text, "信息: 用提供的模式无法找到文件。");
        assert!(!text.contains('\u{fffd}'), "能解出来就不该留替换符：{text}");
    }

    /// 两边都解不干净的字节（这里是纯二进制），仍然要明说并且留下 `�`。
    #[test]
    fn bytes_invalid_in_both_encodings_are_still_flagged() {
        let (text, kind) = decode(&[0xff, 0x00, 0xff]);
        assert_eq!(kind, Decode::Lossy);
        assert!(text.contains('\u{fffd}'), "{text}");
    }

    #[test]
    fn combine_keeps_the_worst_kind() {
        assert_eq!(Decode::Utf8.combine(Decode::Gbk), Decode::Gbk);
        assert_eq!(Decode::Gbk.combine(Decode::Lossy), Decode::Lossy);
        assert_eq!(Decode::Lossy.combine(Decode::Utf8), Decode::Lossy);
        assert_eq!(Decode::Utf8.combine(Decode::Utf8), Decode::Utf8);
    }
}
