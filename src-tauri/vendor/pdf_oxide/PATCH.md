# Kivai 本地补丁（基于 pdf_oxide 0.3.78）

这份源码是 crates.io 上 `pdf_oxide 0.3.78` 的原样拷贝，只改了两处，修
「GBK/Big5/EUC-JP/EUC-KR 字节型 CMap 的字节切分」：

- `src/fonts/unicode_decode.rs`
  - `ByteMode` 增加 `CjkLegacy`：ASCII（< 0x81）1 字节，引导字节（≥ 0x81）2 字节。
  - `get_byte_mode`：先按 CMap 名字判定，`EUC` / `GBK` / `GBpc` / `GB-` / `CNS` /
    `B5` / `KSC` / `KSCms` 走 `CjkLegacy`；自定义 CMap 名才回落到 ToUnicode
    codespace 的判断。
  - `TextCharIter::next` 增加 `CjkLegacy` 分支。
- `src/fonts/font_dict.rs`
  - `decode_cjk_raw_charcode`：单字节码（`char_code <= 0xFF`）按 1 字节解码，
    不再拼成 `[0x00, b]` 交给 encoding_rs。

## 修的是什么

上游把上面这些 CMap 一律当定长 2 字节切分。中文和 ASCII 混排时（`"200年"`、
`" 北    京"`），ASCII 会和后面的引导字节配成假双字节码，整段错位：年鉴 PDF
里 `北京` → `漚 潑￡`、`200年` → `200抔`、`1月` → `惸⒌`。按单字节/双字节变长
切分后解码正常；纯 ASCII 和纯 CJK 的文档输出不变（Transformer 论文逐页比对过）。

## 升级 pdf_oxide 时

重新拷贝新版本 `src/`，把下面三个 hunk 按新代码的手工位置打回去（函数名不变
就能定位），再用年鉴 PDF 的 p17/p18 和 Transformer p4/p6/p8/p11 复测。

```diff
--- a/src/fonts/unicode_decode.rs
+++ b/src/fonts/unicode_decode.rs
@@ pub(crate) enum ByteMode {
     TwoByte,
     /// Shift-JIS variable-width (1 or 2 bytes depending on lead byte)
     ShiftJIS,
+    /// Legacy CJK byte-encoding CMaps (GBK-EUC-H, GB-EUC-H, B5pc-H, KSC-EUC-H,
+    /// EUC-H, …): 1-byte ASCII / 0x80 and 2-byte lead codes (lead ≥ 0x81).
+    /// Unlike `TwoByte`, a run like `"200<GBK 年>"` stays aligned.
+    CjkLegacy,
 }
@@ pub(crate) fn get_byte_mode(font: Option<&FontInfo>) -> ByteMode {
-            // If the ToUnicode CMap declares a 2-byte codespace range, always use
-            // TwoByte mode regardless of the encoding name. ...
-            if let Some(ref lazy_cmap) = font.to_unicode {
-                if lazy_cmap.code_width() == 2 {
-                    return ByteMode::TwoByte;
-                }
-            }
-
-            match &font.encoding {
-                Identity => ByteMode::TwoByte,
+            let named = match &font.encoding {
+                Identity => Some(ByteMode::TwoByte),
                 Standard(name) => {
                     // ... Identity/UCS2/UTF16/H/V → TwoByte; RKSJ → ShiftJIS
-                        ByteMode::TwoByte
+                        Some(ByteMode::TwoByte)
                     } else if name.contains("RKSJ") {
-                        ByteMode::ShiftJIS
+                        Some(ByteMode::ShiftJIS)
                     } else if /* EUC | GBK | GBpc | GB- | CNS | B5 | KSC | KSCms */ {
-                        ByteMode::TwoByte
+                        Some(ByteMode::CjkLegacy)
                     } else {
-                        ByteMode::OneByte
+                        None
                     }
                 },
-                _ => ByteMode::OneByte,
-            }
+                _ => None,
+            };
+            if let Some(mode) = named {
+                return mode;
+            }
+
+            // 自定义 CMap 名：ToUnicode codespace 为 2 字节才用 TwoByte
+            if let Some(ref lazy_cmap) = font.to_unicode {
+                if lazy_cmap.code_width() == 2 {
+                    return ByteMode::TwoByte;
+                }
+            }
+            ByteMode::OneByte
@@ impl Iterator for TextCharIter {
             ByteMode::ShiftJIS => { ... },
+            // GBK / Big5 / EUC-JP / EUC-KR：< 0x81 是 1 字节 ASCII，≥ 0x81 取 2 字节
+            ByteMode::CjkLegacy => {
+                let b = self.bytes[self.index];
+                if b >= 0x81 && self.index + 1 < self.bytes.len() {
+                    (((b as u16) << 8) | (self.bytes[self.index + 1] as u16), 2)
+                } else {
+                    (b as u16, 1)
+                }
+            },
             _ => (self.bytes[self.index] as u16, 1),
```

```diff
--- a/src/fonts/font_dict.rs
+++ b/src/fonts/font_dict.rs
@@ fn decode_cjk_raw_charcode(
     let enc = enc?;
 
+    // 这些 CMap 是变长的：ASCII（以及 GBK 的 0x80）是单字节码。
+    // 拼成 [0x00, b] 会给后面每个字吞掉一个字节并整体错位。
+    if char_code <= 0xFF {
+        let one = [char_code as u8];
+        let (decoded, _, errors) = enc.decode(&one);
+        if errors {
+            return None;
+        }
+        let result = decoded.replace('\u{FFFD}', "");
+        return if result.is_empty() { None } else { Some(result) };
+    }
+
     let bytes: [u8; 2] = [((char_code >> 8) & 0xFF) as u8, (char_code & 0xFF) as u8];
```
