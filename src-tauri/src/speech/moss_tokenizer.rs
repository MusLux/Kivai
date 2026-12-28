//! MOSS-TTS-Nano 的 SentencePiece 分词器（纯 Rust）。
//!
//! 模型 `tokenizer.model` 是 SentencePiece BPE（`model_type = 2`，开启
//! byte fallback，规范化规则 `nmt_nfkc` 存在 `precompiled_charsmap` 里）。
//! 这里只复刻推理需要的部分：解析 ModelProto、按预编译规范化表做
//! `nmt_nfkc` + 空白处理、BPE 合并、byte fallback。流程与 SentencePiece
//! 的 `normalizer.cc` / `bpe_model.cc` / `sentencepiece_processor.cc` 对齐。

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

const SPACE_SYMBOL: &[u8] = "\u{2581}".as_bytes(); // ▁
const REPLACEMENT_CHAR: &[u8] = "\u{FFFD}".as_bytes();

const TYPE_NORMAL: u32 = 1;
const TYPE_UNKNOWN: u32 = 2;
const TYPE_CONTROL: u32 = 3;
const TYPE_USER_DEFINED: u32 = 4;
const TYPE_UNUSED: u32 = 5;
const TYPE_BYTE: u32 = 6;

type Result<T> = std::result::Result<T, String>;

/// 解析好的 SentencePiece 分词器。
pub struct Tokenizer {
    types: Vec<u32>,
    scores: Vec<f32>,
    piece_to_id: HashMap<Vec<u8>, i32>,
    unk_id: i32,
    byte_ids: [i32; 256],
    byte_fallback: bool,
    user_defined: Vec<Vec<u8>>,
    normalizer: Normalizer,
}

impl Tokenizer {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let proto = parse_model_proto(bytes)?;
        let types: Vec<u32> = proto.pieces.iter().map(|p| p.ty).collect();
        let scores: Vec<f32> = proto.pieces.iter().map(|p| p.score).collect();
        let pieces: Vec<Vec<u8>> = proto.pieces.into_iter().map(|p| p.piece).collect();
        if pieces.is_empty() {
            return Err("分词器里没有任何词表项。".into());
        }
        let mut piece_to_id = HashMap::with_capacity(pieces.len());
        let mut unk_id = -1i32;
        let mut byte_ids = [-1i32; 256];
        let mut user_defined = Vec::new();
        for (i, piece) in pieces.iter().enumerate() {
            if piece.is_empty() {
                return Err(format!("分词器第 {i} 个词表项是空的。"));
            }
            if piece.contains(&0) {
                return Err(format!("分词器第 {i} 个词表项包含 NUL 字节。"));
            }
            if piece_to_id.insert(piece.clone(), i as i32).is_some() {
                return Err(format!(
                    "分词器词表里有重复项：{}",
                    String::from_utf8_lossy(piece)
                ));
            }
            match types[i] {
                TYPE_UNKNOWN => {
                    if unk_id >= 0 {
                        return Err("分词器里定义了多个 UNKNOWN 项。".into());
                    }
                    unk_id = i as i32;
                }
                TYPE_USER_DEFINED => user_defined.push(piece.clone()),
                TYPE_BYTE => {
                    if let Some(byte) = piece_to_byte(piece) {
                        byte_ids[byte as usize] = i as i32;
                    } else {
                        return Err(format!(
                            "分词器里的 BYTE 项格式不对：{}",
                            String::from_utf8_lossy(piece)
                        ));
                    }
                }
                _ => {}
            }
        }
        if unk_id < 0 {
            return Err("分词器里没有 UNKNOWN 项。".into());
        }
        if proto.byte_fallback {
            if byte_ids.iter().any(|&id| id < 0) {
                return Err("分词器开启了 byte fallback，但缺少 256 个字节项。".into());
            }
        }
        // 最长的排前面，便于做最长前缀匹配。
        user_defined.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let normalizer = Normalizer::new(&proto.normalizer, &user_defined)?;
        Ok(Self {
            types,
            scores,
            piece_to_id,
            unk_id,
            byte_ids,
            byte_fallback: proto.byte_fallback,
            user_defined,
            normalizer,
        })
    }

    /// 把一段文本编码成 token id（不带 BOS/EOS，与官方运行时的
    /// `sp_model.encode(text, out_type=int)` 一致）。
    pub fn encode(&self, text: &str) -> Result<Vec<i32>> {
        let normalized = self.normalizer.normalize(text.as_bytes())?;
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        let result = self.encode_bpe(&normalized);
        Ok(self.populate_ids(result))
    }

    /// 只分词、不查询 id，测试/调试用。
    #[cfg(test)]
    fn encode_pieces(&self, text: &str) -> Result<Vec<String>> {
        let normalized = self.normalizer.normalize(text.as_bytes())?;
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .encode_bpe(&normalized)
            .into_iter()
            .map(|(piece, _)| String::from_utf8_lossy(&piece).into_owned())
            .collect())
    }

    fn piece_to_id(&self, piece: &[u8]) -> Option<i32> {
        self.piece_to_id.get(piece).copied()
    }

    fn is_reserved(&self, id: i32) -> bool {
        match self.types.get(id as usize) {
            Some(ty) => !matches!(*ty, TYPE_NORMAL | TYPE_USER_DEFINED | TYPE_UNUSED),
            None => true,
        }
    }

    fn is_unused(&self, id: i32) -> bool {
        self.types.get(id as usize).copied() == Some(TYPE_UNUSED)
    }

    fn prefix_match_user_defined(&self, input: &[u8]) -> Option<usize> {
        self.user_defined
            .iter()
            .find(|piece| input.starts_with(piece))
            .map(|piece| piece.len())
    }

    /// 返回 `(piece_bytes, id)` 列表（id 可能是 unk）。
    fn encode_bpe(&self, normalized: &[u8]) -> Vec<(Vec<u8>, i32)> {
        #[derive(Clone, Copy)]
        struct Symbol {
            start: usize,
            len: usize,
            prev: i32,
            next: i32,
            freeze: bool,
        }
        let mut symbols: Vec<Symbol> = Vec::with_capacity(normalized.len());
        let mut pos = 0usize;
        while pos < normalized.len() {
            let ud_len = self.prefix_match_user_defined(&normalized[pos..]);
            let (len, freeze) = match ud_len {
                Some(len) if len > 0 => (len, true),
                _ => (
                    one_char_len(normalized[pos]).min(normalized.len() - pos),
                    false,
                ),
            };
            let index = symbols.len() as i32;
            symbols.push(Symbol {
                start: pos,
                len,
                prev: index - 1,
                next: -1,
                freeze,
            });
            if index > 0 {
                symbols[(index - 1) as usize].next = index;
            }
            pos += len;
        }
        if symbols.is_empty() {
            return Vec::new();
        }

        struct SymbolPair {
            score: f32,
            left: u32,
            right: u32,
            size: usize,
        }
        impl PartialEq for SymbolPair {
            fn eq(&self, other: &Self) -> bool {
                self.score == other.score && self.left == other.left && self.right == other.right
            }
        }
        impl Eq for SymbolPair {}
        impl PartialOrd for SymbolPair {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for SymbolPair {
            fn cmp(&self, other: &Self) -> Ordering {
                // 高分优先；同分时左边的（下标小的）先合并，和官方
                // priority_queue 的比较器一致。
                match self.score.total_cmp(&other.score) {
                    Ordering::Equal => other.left.cmp(&self.left),
                    ord => ord,
                }
            }
        }

        let mut agenda: BinaryHeap<SymbolPair> = BinaryHeap::new();
        let mut rev_merge: HashMap<Vec<u8>, (Vec<u8>, Vec<u8>)> = HashMap::new();
        let piece_of = |symbols: &[Symbol], n: usize| -> &[u8] {
            let s = symbols[n];
            &normalized[s.start..s.start + s.len]
        };
        let maybe_add = |left: i32,
                             right: i32,
                             symbols: &[Symbol],
                             agenda: &mut BinaryHeap<SymbolPair>,
                             rev_merge: &mut HashMap<Vec<u8>, (Vec<u8>, Vec<u8>)>| {
            if left < 0 || right < 0 {
                return;
            }
            let l = left as usize;
            let r = right as usize;
            if symbols[l].freeze || symbols[r].freeze || symbols[l].len == 0 || symbols[r].len == 0 {
                return;
            }
            let piece = &normalized[symbols[l].start..symbols[r].start + symbols[r].len];
            let Some(id) = self.piece_to_id(piece) else {
                return;
            };
            if id == self.unk_id || self.is_reserved(id) {
                return;
            }
            agenda.push(SymbolPair {
                score: self.scores[id as usize],
                left: left as u32,
                right: right as u32,
                size: piece.len(),
            });
            if self.is_unused(id) {
                rev_merge.insert(
                    piece.to_vec(),
                    (
                        piece_of(symbols, l).to_vec(),
                        piece_of(symbols, r).to_vec(),
                    ),
                );
            }
        };
        if symbols.len() > 1 {
            for left in 0..symbols.len() - 1 {
                maybe_add(
                    left as i32,
                    left as i32 + 1,
                    &symbols,
                    &mut agenda,
                    &mut rev_merge,
                );
            }
        }
        while let Some(top) = agenda.pop() {
            let l = top.left as usize;
            let r = top.right as usize;
            if l >= symbols.len()
                || r >= symbols.len()
                || symbols[l].len == 0
                || symbols[r].len == 0
                || symbols[l].len + symbols[r].len != top.size
            {
                continue;
            }
            symbols[l].len += symbols[r].len;
            let next_index = symbols[r].next;
            symbols[l].next = next_index;
            if next_index >= 0 {
                symbols[next_index as usize].prev = top.left as i32;
            }
            symbols[r].len = 0;
            maybe_add(
                symbols[l].prev,
                top.left as i32,
                &symbols,
                &mut agenda,
                &mut rev_merge,
            );
            maybe_add(
                top.left as i32,
                symbols[l].next,
                &symbols,
                &mut agenda,
                &mut rev_merge,
            );
        }

        fn resegment(
            tokenizer: &Tokenizer,
            piece: &[u8],
            out: &mut Vec<(Vec<u8>, i32)>,
            depth: usize,
            rev_merge: &HashMap<Vec<u8>, (Vec<u8>, Vec<u8>)>,
        ) {
            let id = tokenizer.piece_to_id(piece).unwrap_or(tokenizer.unk_id);
            if depth > 100 {
                out.push((piece.to_vec(), id));
                return;
            }
            if id == tokenizer.unk_id || tokenizer.is_reserved(id) {
                out.push((piece.to_vec(), tokenizer.unk_id));
                return;
            }
            if !tokenizer.is_unused(id) {
                out.push((piece.to_vec(), id));
                return;
            }
            match rev_merge.get(piece) {
                Some((left, right)) => {
                    resegment(tokenizer, left, out, depth + 1, rev_merge);
                    resegment(tokenizer, right, out, depth + 1, rev_merge);
                }
                None => out.push((piece.to_vec(), tokenizer.unk_id)),
            }
        }

        let mut out = Vec::new();
        let mut index = 0i32;
        while index != -1 {
            let idx = index as usize;
            if idx >= symbols.len() {
                break;
            }
            let piece = &normalized[symbols[idx].start..symbols[idx].start + symbols[idx].len];
            resegment(self, piece, &mut out, 0, &rev_merge);
            index = symbols[idx].next;
        }
        out
    }

    fn populate_ids(&self, result: Vec<(Vec<u8>, i32)>) -> Vec<i32> {
        let mut out = Vec::with_capacity(result.len());
        let mut is_prev_unk = false;
        for (piece, id) in result {
            if self.types.get(id as usize).copied() == Some(TYPE_CONTROL) {
                out.push(id);
                is_prev_unk = false;
                continue;
            }
            let is_unk = id == self.unk_id
                || self.types.get(id as usize).copied() == Some(TYPE_UNKNOWN);
            if is_unk && self.byte_fallback {
                for &byte in &piece {
                    out.push(self.byte_ids[byte as usize]);
                }
            } else if !is_prev_unk || !is_unk {
                out.push(id);
            }
            is_prev_unk = is_unk;
        }
        out
    }
}

fn byte_to_piece(byte: u8) -> Vec<u8> {
    format!("<0x{byte:02X}>").into_bytes()
}

fn piece_to_byte(piece: &[u8]) -> Option<u8> {
    // 只有 256 种合法写法，直接线性检查或按前缀/后缀解析。
    if piece.len() != 6 || !piece.starts_with(b"<0x") || piece[5] != b'>' {
        return None;
    }
    let hi = hex_val(piece[3])?;
    let lo = hex_val(piece[4])?;
    let b = (hi << 4) | lo;
    if byte_to_piece(b) == piece {
        Some(b)
    } else {
        None // 必须是大写十六进制
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

fn one_char_len(first: u8) -> usize {
    const TABLE: [usize; 16] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 3, 4];
    TABLE[(first >> 4) as usize]
}

/// 按 SentencePiece 的 `DecodeUTF8` 规则判断一段输入是否是合法 UTF-8 前缀字符。
/// 返回消费的字节数；非法时返回 `None`（调用方消费 1 字节并输出 U+FFFD）。
fn decode_utf8_valid(input: &[u8]) -> Option<usize> {
    let Some(&b0) = input.first() else {
        return None;
    };
    if b0 < 0x80 {
        return Some(1);
    }
    let is_trail = |b: u8| (b & 0xC0) == 0x80;
    let valid_cp = |cp: u32| cp < 0xD800 || (0xE000..=0x10FFFF).contains(&cp);
    if input.len() >= 2 && (b0 & 0xE0) == 0xC0 {
        let cp = (((b0 & 0x1F) as u32) << 6) | ((input[1] & 0x3F) as u32);
        if is_trail(input[1]) && cp >= 0x80 && valid_cp(cp) {
            return Some(2);
        }
        return None;
    }
    if input.len() >= 3 && (b0 & 0xF0) == 0xE0 {
        let cp = (((b0 & 0x0F) as u32) << 12)
            | (((input[1] & 0x3F) as u32) << 6)
            | ((input[2] & 0x3F) as u32);
        if is_trail(input[1]) && is_trail(input[2]) && cp >= 0x800 && valid_cp(cp) {
            return Some(3);
        }
        return None;
    }
    if input.len() >= 4 && (b0 & 0xF8) == 0xF0 {
        let cp = (((b0 & 0x07) as u32) << 18)
            | (((input[1] & 0x3F) as u32) << 12)
            | (((input[2] & 0x3F) as u32) << 6)
            | ((input[3] & 0x3F) as u32);
        if is_trail(input[1])
            && is_trail(input[2])
            && is_trail(input[3])
            && cp >= 0x10000
            && valid_cp(cp)
        {
            return Some(4);
        }
    }
    None
}

// ── 规范化 ──────────────────────────────────────────────────────────────

struct Normalizer {
    trie: Option<DoubleArray>,
    normalized: Vec<u8>,
    add_dummy_prefix: bool,
    remove_extra_whitespaces: bool,
    escape_whitespaces: bool,
    treat_whitespace_as_suffix: bool,
    user_defined: Vec<Vec<u8>>,
}

impl Normalizer {
    fn new(spec: &NormalizerSpec, user_defined: &[Vec<u8>]) -> Result<Self> {
        let (trie, normalized) = if spec.precompiled_charsmap.is_empty() {
            (None, Vec::new())
        } else {
            let blob = &spec.precompiled_charsmap;
            if blob.len() <= 4 {
                return Err("规范化规则数据损坏（太短）。".into());
            }
            let trie_size = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
            if trie_size >= blob.len() - 4 {
                return Err("规范化规则数据损坏（Trie 长度越界）。".into());
            }
            if trie_size < 1024 || trie_size % 1024 != 0 {
                return Err("规范化规则数据损坏（Trie 长度不是 1024 的整数倍）。".into());
            }
            let trie_blob = &blob[4..4 + trie_size];
            let normalized = &blob[4 + trie_size..];
            if normalized.is_empty() || *normalized.last().unwrap() != 0 {
                return Err("规范化规则数据损坏（替换表没有以 NUL 结尾）。".into());
            }
            let mut units = Vec::with_capacity(trie_blob.len() / 4);
            for chunk in trie_blob.chunks_exact(4) {
                units.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
            let trie = DoubleArray { units };
            trie.validate(normalized.len())?;
            (Some(trie), normalized.to_vec())
        };
        Ok(Self {
            trie,
            normalized,
            add_dummy_prefix: spec.add_dummy_prefix,
            remove_extra_whitespaces: spec.remove_extra_whitespaces,
            escape_whitespaces: spec.escape_whitespaces,
            treat_whitespace_as_suffix: spec.treat_whitespace_as_suffix,
            user_defined: user_defined.to_vec(),
        })
    }

    /// 规范化结果可能是空串（输入全是空白）。
    fn normalize(&self, input: &[u8]) -> Result<Vec<u8>> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        let mut rest = input;
        if self.remove_extra_whitespaces {
            while !rest.is_empty() {
                let (piece, consumed) = self.normalize_prefix(rest)?;
                if piece != b" " {
                    break;
                }
                rest = &rest[consumed..];
            }
        }
        if rest.is_empty() {
            return Ok(Vec::new());
        }
        let space_symbol: &[u8] = if self.escape_whitespaces {
            SPACE_SYMBOL
        } else {
            b" "
        };
        let mut normalized: Vec<u8> = Vec::with_capacity(rest.len() * 3 / 2);
        if !self.treat_whitespace_as_suffix && self.add_dummy_prefix {
            normalized.extend_from_slice(space_symbol);
        }
        let mut is_prev_space = self.remove_extra_whitespaces;
        while !rest.is_empty() {
            let (piece, consumed) = self.normalize_prefix(rest)?;
            let mut sp: &[u8] = &piece;
            if is_prev_space {
                while sp.first() == Some(&b' ') {
                    sp = &sp[1..];
                }
            }
            if !sp.is_empty() {
                for &byte in sp {
                    if byte == b' ' {
                        normalized.extend_from_slice(space_symbol);
                    } else {
                        normalized.push(byte);
                    }
                }
                is_prev_space = sp.last() == Some(&b' ');
            }
            rest = &rest[consumed..];
            if !self.remove_extra_whitespaces {
                is_prev_space = false;
            }
        }
        if self.remove_extra_whitespaces {
            while normalized.ends_with(space_symbol) {
                let new_len = normalized.len() - space_symbol.len();
                normalized.truncate(new_len);
            }
        }
        if self.treat_whitespace_as_suffix && self.add_dummy_prefix {
            normalized.extend_from_slice(space_symbol);
        }
        Ok(normalized)
    }

    /// 返回 `(替换后的字节, 消费的原文字节数)`。
    fn normalize_prefix(&self, input: &[u8]) -> Result<(Vec<u8>, usize)> {
        if input.is_empty() {
            return Ok((Vec::new(), 0));
        }
        // 先看用户自定义符号（特殊 token）：原样保留。
        if let Some(piece) = self
            .user_defined
            .iter()
            .find(|piece| input.starts_with(piece))
        {
            return Ok((piece.clone(), piece.len()));
        }
        if let Some(trie) = &self.trie {
            let mut longest_length = 0usize;
            let mut longest_value = 0usize;
            for (value, length) in trie.common_prefix_search(input) {
                if length > longest_length {
                    longest_length = length;
                    longest_value = value as usize;
                }
            }
            if longest_length != 0
                && longest_length <= input.len()
                && longest_value < self.normalized.len()
            {
                let tail = &self.normalized[longest_value..];
                let end = tail
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| "规范化规则数据损坏（替换串没有结束符）。".to_string())?;
                return Ok((tail[..end].to_vec(), longest_length));
            }
        }
        match decode_utf8_valid(input) {
            Some(len) => Ok((input[..len].to_vec(), len)),
            None => Ok((REPLACEMENT_CHAR.to_vec(), 1)),
        }
    }
}

struct DoubleArray {
    units: Vec<u32>,
}

impl DoubleArray {
    fn has_leaf(unit: u32) -> bool {
        ((unit >> 8) & 1) == 1
    }
    fn value(unit: u32) -> u32 {
        unit & 0x7FFF_FFFF
    }
    fn label(unit: u32) -> u32 {
        unit & (0x8000_0000 | 0xFF)
    }
    fn offset(unit: u32) -> u32 {
        (unit >> 10) << ((unit & (1 << 9)) >> 6)
    }

    fn validate(&self, max_value_limit: usize) -> Result<()> {
        if self.units.is_empty() {
            return Err("规范化规则数据损坏（Trie 为空）。".into());
        }
        let size = self.units.len();
        let u0 = self.units[0];
        if Self::label(u0) != 0
            || Self::has_leaf(u0)
            || Self::offset(u0) == 0
            || ((Self::offset(u0)) | 0xFF) as usize >= size
        {
            return Err("规范化规则数据损坏（Trie 头部无效）。".into());
        }
        for i in 1..size {
            let unit = self.units[i];
            if Self::label(unit) <= 0xFF {
                let slot = (i as u32 ^ Self::offset(unit)) as usize;
                if (slot | 0xFF) >= size {
                    return Err("规范化规则数据损坏（Trie 偏移越界）。".into());
                }
                if Self::has_leaf(unit) && Self::label(self.units[slot]) <= 0xFF {
                    return Err("规范化规则数据损坏（Trie 叶子无效）。".into());
                }
            } else if Self::value(unit) as usize >= max_value_limit {
                return Err("规范化规则数据损坏（替换表下标越界）。".into());
            }
        }
        Ok(())
    }

    fn common_prefix_search(&self, key: &[u8]) -> Vec<(u32, usize)> {
        let mut results = Vec::new();
        if key.is_empty() || self.units.is_empty() {
            return results;
        }
        let mut node_pos = 0usize;
        let mut unit = self.units[0];
        node_pos ^= Self::offset(unit) as usize;
        for (i, &byte) in key.iter().enumerate() {
            node_pos ^= byte as usize;
            let Some(&next) = self.units.get(node_pos) else {
                break;
            };
            unit = next;
            if Self::label(unit) != byte as u32 {
                break;
            }
            node_pos ^= Self::offset(unit) as usize;
            if Self::has_leaf(unit) {
                if let Some(&leaf) = self.units.get(node_pos) {
                    results.push((Self::value(leaf), i + 1));
                }
            }
            if results.len() >= 32 {
                break;
            }
        }
        results
    }
}

// ── ModelProto 最小 protobuf 解析 ─────────────────────────────────────────

struct ModelProto {
    pieces: Vec<Piece>,
    byte_fallback: bool,
    normalizer: NormalizerSpec,
}

struct Piece {
    piece: Vec<u8>,
    score: f32,
    ty: u32,
}

struct NormalizerSpec {
    precompiled_charsmap: Vec<u8>,
    add_dummy_prefix: bool,
    remove_extra_whitespaces: bool,
    escape_whitespaces: bool,
    treat_whitespace_as_suffix: bool,
}

impl Default for NormalizerSpec {
    fn default() -> Self {
        Self {
            precompiled_charsmap: Vec::new(),
            add_dummy_prefix: true,
            remove_extra_whitespaces: true,
            escape_whitespaces: true,
            treat_whitespace_as_suffix: false,
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn done(&self) -> bool {
        self.pos >= self.data.len()
    }
    fn varint(&mut self) -> Result<u64> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            if self.pos >= self.data.len() {
                return Err("分词器文件不是合法的 protobuf（varint 截断）。".into());
            }
            let byte = self.data[self.pos];
            self.pos += 1;
            if shift >= 64 {
                return Err("分词器文件不是合法的 protobuf（varint 过长）。".into());
            }
            result |= ((byte & 0x7F) as u64) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.varint()? as usize;
        if len > self.data.len().saturating_sub(self.pos) {
            return Err("分词器文件不是合法的 protobuf（长度越界）。".into());
        }
        let out = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }
    fn fixed32(&mut self) -> Result<[u8; 4]> {
        if self.data.len().saturating_sub(self.pos) < 4 {
            return Err("分词器文件不是合法的 protobuf（fixed32 截断）。".into());
        }
        let out = [
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ];
        self.pos += 4;
        Ok(out)
    }
    fn skip(&mut self, wire: u64) -> Result<()> {
        match wire {
            0 => {
                self.varint()?;
            }
            1 => {
                if self.data.len().saturating_sub(self.pos) < 8 {
                    return Err("分词器文件不是合法的 protobuf（fixed64 截断）。".into());
                }
                self.pos += 8;
            }
            2 => {
                self.bytes()?;
            }
            5 => {
                self.fixed32()?;
            }
            other => {
                return Err(format!("分词器文件不是合法的 protobuf（不支持的线类型 {other}）。"));
            }
        }
        Ok(())
    }
}

fn parse_model_proto(bytes: &[u8]) -> Result<ModelProto> {
    let mut reader = Reader::new(bytes);
    let mut pieces = Vec::new();
    let mut byte_fallback = false;
    let mut normalizer = NormalizerSpec::default();
    while !reader.done() {
        let key = reader.varint()?;
        let field = key >> 3;
        let wire = key & 7;
        match (field, wire) {
            (1, 2) => {
                let body = reader.bytes()?;
                pieces.push(parse_piece(body)?);
            }
            (2, 2) => {
                let body = reader.bytes()?;
                parse_trainer_spec(body, &mut byte_fallback)?;
            }
            (3, 2) => {
                let body = reader.bytes()?;
                parse_normalizer_spec(body, &mut normalizer)?;
            }
            _ => reader.skip(wire)?,
        }
    }
    Ok(ModelProto {
        pieces,
        byte_fallback,
        normalizer,
    })
}

fn parse_piece(body: &[u8]) -> Result<Piece> {
    let mut reader = Reader::new(body);
    let mut piece = Vec::new();
    let mut score = 0f32;
    let mut ty = TYPE_NORMAL;
    while !reader.done() {
        let key = reader.varint()?;
        let field = key >> 3;
        let wire = key & 7;
        match (field, wire) {
            (1, 2) => piece = reader.bytes()?.to_vec(),
            (2, 5) => score = f32::from_le_bytes(reader.fixed32()?),
            (3, 0) => ty = reader.varint()? as u32,
            _ => reader.skip(wire)?,
        }
    }
    Ok(Piece { piece, score, ty })
}

fn parse_trainer_spec(body: &[u8], byte_fallback: &mut bool) -> Result<()> {
    let mut reader = Reader::new(body);
    while !reader.done() {
        let key = reader.varint()?;
        let field = key >> 3;
        let wire = key & 7;
        match (field, wire) {
            (35, 0) => *byte_fallback = reader.varint()? != 0,
            _ => reader.skip(wire)?,
        }
    }
    Ok(())
}

fn parse_normalizer_spec(body: &[u8], spec: &mut NormalizerSpec) -> Result<()> {
    let mut reader = Reader::new(body);
    while !reader.done() {
        let key = reader.varint()?;
        let field = key >> 3;
        let wire = key & 7;
        match (field, wire) {
            (2, 2) => spec.precompiled_charsmap = reader.bytes()?.to_vec(),
            (3, 0) => spec.add_dummy_prefix = reader.varint()? != 0,
            (4, 0) => spec.remove_extra_whitespaces = reader.varint()? != 0,
            (5, 0) => spec.escape_whitespaces = reader.varint()? != 0,
            (6, 2) => {
                // 自定义规则名（normalization_rule_tsv）仅在训练时使用，推理忽略。
                reader.skip(wire)?;
            }
            _ => reader.skip(wire)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled_tokenizer() -> Option<Tokenizer> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tts-pack/kivai_tts_moss_nano/models/tokenizer.model");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            // 源码仓库不带 tts-pack；解压 Release 附件后这些测试仍会完整跑。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("读取 {} 失败：{e}", path.display()),
        };
        Some(Tokenizer::from_bytes(&bytes).expect("解析官方 tokenizer.model"))
    }

    #[test]
    fn golden_text_samples_match_official_ids() {
        let Some(tok) = bundled_tokenizer() else { return };
        let zh = "欢迎关注模思智能、上海创智学院与复旦大学自然语言处理实验室。";
        assert_eq!(
            tok.encode(zh).expect("zh"),
            vec![
                8651, 2691, 11099, 10670, 7669, 10508, 4627, 11074, 11315, 6439, 10617,
                10859, 11643, 2957, 1531, 4139, 2305, 4146, 11255, 10382
            ]
        );
        let en = "OpenMOSS Team is jointly established by Shanghai Innovation Institution, Fudan University NLP Lab, and MOSI Intelligence, exploring an innovative development model centered on deep integration of industry, academia, and research.";
        assert_eq!(
            tok.encode(en).expect("en"),
            vec![
                543, 7317, 10468, 10513, 10412, 10412, 2427, 378, 343, 1048, 891, 372, 7072,
                10368, 3037, 637, 2496, 339, 1925, 1053, 8274, 463, 3965, 6718, 10364, 574, 770,
                279, 7019, 505, 10495, 10490, 8732, 10364, 311, 435, 10513, 10412, 10391, 4771,
                4156, 473, 851, 10364, 2092, 4235, 397, 9077, 1606, 6210, 4871, 291, 2313, 624,
                346, 3129, 8632, 463, 308, 4063, 10364, 833, 394, 557, 827, 10364, 311, 3489,
                10380
            ]
        );
    }

    #[test]
    fn empty_and_whitespace_edges() {
        let Some(tok) = bundled_tokenizer() else { return };
        assert!(tok.encode("").expect("空串").is_empty());
        assert!(tok.encode("   \t\n ").expect("纯空白").is_empty());
        // 首尾/重复空白被折叠，开头自动加虚拟空格，所以与无空白版本一致。
        assert_eq!(
            tok.encode("  Hello   world  ").expect("spaces"),
            tok.encode("Hello world").expect("plain")
        );
    }

    #[test]
    fn unknown_characters_fall_back_to_byte_pieces() {
        let Some(tok) = bundled_tokenizer() else { return };
        // 一个基本平面以外的 emoji 不在 charsmap 里，走 byte fallback。
        // 规范化会自动加一个 ▁ 前缀，所以首个 token 是它，后面 4 个是字节项。
        let ids = tok.encode("\u{1F600}").expect("emoji");
        assert_eq!(ids.len(), 5, "应为 ▁ + 4 个字节项：{ids:?}");
        let expected: Vec<i32> = "\u{1F600}"
            .as_bytes()
            .iter()
            .map(|&b| tok.byte_ids[b as usize])
            .collect();
        assert_eq!(ids[1..], expected[..]);
    }

    #[test]
    fn normalized_pieces_use_space_symbol_and_nfkc() {
        let Some(tok) = bundled_tokenizer() else { return };
        // 全角字母经 nmt_nfkc 转半角；整段文本不应出现 U+FF21 原样字节。
        let ids = tok.encode("ＡＢＣ").expect("fullwidth");
        assert_eq!(ids, tok.encode("ABC").expect("ascii"));
        // 分词片段应带 ▁ 前缀。
        let pieces = tok.encode_pieces("hello").expect("pieces");
        assert!(!pieces.is_empty());
        assert!(pieces[0].starts_with('▁'), "首个片段应以 ▁ 开头：{pieces:?}");
    }
}
