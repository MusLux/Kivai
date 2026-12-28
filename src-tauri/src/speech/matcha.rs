//! Matcha TTS（icefall zh-en）的宿主内实现：文本前端 + 声学模型 + Vocos 声码器。
//!
//! 文本前端和推理流程对齐 sherpa-onnx 的 `offline-tts-matcha-impl.h` /
//! `offline-tts-matcha-model.cc` / `vocos-vocoder.cc` / `istft.cc`：
//! - 中文标点替换 → 按全部标点切句 → 按词数合并短句 → 按词数拆长句；
//! - 词典最长匹配（中文按字、英文按空格连词），音素串查 tokens.txt；
//! - 声学模型输入 `x / x_length / noise_scale / length_scale / (sid)`；
//! - 声码器输出 (mag, x, y) 合成为复数谱，再用 Hann 窗 iSTFT 还原波形。
//!
//! 这里不引入 sherpa-onnx / Python，也不做额外的文本正则：词典里没有的字/词
//! 会跳过并在结果 `warnings` 里点名，全部跳空则直接报错。

use super::audio;
use super::engine::{LocalTtsEngine, SynthAudio, SynthRequest};
use crate::deep::extension::manifest::MatchaTts;
use crate::media::speech::SpeechFormat;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Vocos 默认窗长/FFT 大小等（与 sherpa/kaldi-native-fbank 的默认值一致）。
#[derive(Clone, Copy, Debug)]
struct VocoderMeta {
    n_fft: usize,
    hop_length: usize,
    win_length: usize,
    center: bool,
    normalized: bool,
    sample_rate: u32,
}

#[derive(Clone, Debug)]
struct ModelMeta {
    sample_rate: u32,
    pad_id: i64,
    add_blank: bool,
    need_vocoder: bool,
}

struct Tokens {
    /// 符号字符串 → id（含多字符音素、单字符、空格）。
    str2id: HashMap<String, i64>,
    /// 单个 Unicode 码点 → id（IPA 模型用）。
    char2id: HashMap<char, i64>,
}

struct Lexicons {
    /// 多字符 token 的音素表（拼音 / 英文多字符音素）。
    str: HashMap<String, Vec<String>>,
    /// 单码点 IPA 音素表。
    ipa: HashMap<String, Vec<char>>,
    max_phrase_len: usize,
}

struct Loaded {
    meta: ModelMeta,
    vocoder_meta: Option<VocoderMeta>,
    tokens: Tokens,
    lexicon: Lexicons,
    acoustic: Session,
    acoustic_inputs: Vec<String>,
    vocoder: Option<Session>,
    vocoder_input: String,
}

pub struct MatchaEngine {
    spec: MatchaTts,
    root: PathBuf,
    loaded: Mutex<Option<Loaded>>,
}

impl MatchaEngine {
    pub fn new(spec: MatchaTts, root: PathBuf) -> Self {
        Self {
            spec,
            root,
            loaded: Mutex::new(None),
        }
    }

    fn ensure_loaded(&self) -> Result<std::sync::MutexGuard<'_, Option<Loaded>>, String> {
        let mut guard = self
            .loaded
            .lock()
            .map_err(|_| "本地配音引擎的内部锁坏了，重启 Kivai 后再试。".to_string())?;
        if guard.is_none() {
            *guard = Some(load(&self.spec, &self.root)?);
        }
        Ok(guard)
    }
}

impl LocalTtsEngine for MatchaEngine {
    fn synthesize(&self, req: &SynthRequest) -> Result<SynthAudio, String> {
        let text = req.text.trim();
        if text.is_empty() {
            return Err("要合成的文本是空的。".into());
        }
        let speed = req
            .speed
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0);
        let mut guard = self.ensure_loaded()?;
        let loaded = guard.as_mut().expect("刚载入过");
        let (ids, warnings) = text_to_ids(text, &loaded.tokens, &loaded.lexicon, &loaded.meta)?;
        if ids.is_empty() {
            return Err("文本里没有能发音的内容（词典里找不到对应的字/词）。".into());
        }
        let pcm = run_model(loaded, &ids, speed)?;
        let sample_rate = loaded.meta.sample_rate.max(1);
        let bytes = audio::wav(&pcm, sample_rate);
        Ok(SynthAudio {
            bytes,
            mime: SpeechFormat::Wav.mime().to_string(),
            format: SpeechFormat::Wav,
            sample_rate,
            warnings,
        })
    }

    fn supports_speed(&self) -> bool {
        true
    }
}

// ── 加载 ────────────────────────────────────────────────────────────────

fn load(spec: &MatchaTts, root: &Path) -> Result<Loaded, String> {
    let model_path = root.join(&spec.model);
    let vocoder_path = root.join(&spec.vocoder);
    let lexicon_path = root.join(&spec.lexicon);
    let tokens_path = root.join(&spec.tokens);
    verify_sha256(
        &model_path,
        spec.sha256.get("model").map(String::as_str),
        "声学模型",
    )?;
    verify_sha256(
        &vocoder_path,
        spec.sha256.get("vocoder").map(String::as_str),
        "声码器",
    )?;
    verify_sha256(
        &lexicon_path,
        spec.sha256.get("lexicon").map(String::as_str),
        "发音词典",
    )?;
    verify_sha256(
        &tokens_path,
        spec.sha256.get("tokens").map(String::as_str),
        "音素表",
    )?;

    let tokens = read_tokens(&tokens_path)?;
    let lexicon = parse_lexicon_file(&lexicon_path)?;

    let env = crate::embedding::builtin::voice_environment().map_err(|e| e.to_string())?;
    let acoustic = load_session(env, &model_path, "声学模型")?;
    let acoustic_inputs = acoustic
        .inputs()
        .iter()
        .map(|i| i.name().to_string())
        .collect::<Vec<_>>();
    let acoustic_outputs = acoustic
        .outputs()
        .iter()
        .map(|o| o.name().to_string())
        .collect::<Vec<_>>();
    if acoustic_inputs.is_empty() || acoustic_outputs.is_empty() {
        return Err("声学模型清单里没有输入或输出。".into());
    }

    let meta_raw = acoustic
        .metadata()
        .map_err(|e| format!("读取声学模型元数据失败：{e}"))?;
    let meta_sample_rate = meta_raw
        .custom("sample_rate")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(spec.sample_rate)
        .max(1);
    let voice = meta_raw
        .custom("voice")
        .unwrap_or_else(|| "en-us".to_string());
    let is_zh_en = voice.trim() == "zh en-us";
    let pad_id = meta_raw
        .custom("pad_id")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let add_blank = !is_zh_en;
    let need_vocoder = acoustic_outputs.first().map(String::as_str) != Some("audio_output");
    let meta = ModelMeta {
        sample_rate: meta_sample_rate,
        pad_id,
        add_blank,
        need_vocoder,
    };

    let (vocoder, vocoder_meta, vocoder_input) = if need_vocoder {
        let session = load_session(env, &vocoder_path, "声码器")?;
        let input = session
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .ok_or_else(|| "声码器没有输入。".to_string())?;
        let vm = read_vocoder_meta(&session, spec)?;
        if vm.sample_rate != meta_sample_rate {
            return Err(format!(
                "声码器采样率（{} Hz）和声学模型（{} Hz）不一致，请更换与模型匹配的声码器。",
                vm.sample_rate, meta_sample_rate
            ));
        }
        (Some(session), Some(vm), input)
    } else {
        (None, None, String::new())
    };

    drop(meta_raw);
    Ok(Loaded {
        meta,
        vocoder_meta,
        tokens,
        lexicon,
        acoustic,
        acoustic_inputs,
        vocoder,
        vocoder_input,
    })
}

fn load_session(
    env: &'static ort::environment::Environment,
    path: &Path,
    label: &str,
) -> Result<Session, String> {
    Session::builder(env)
        .map_err(|e| format!("创建{label}会话失败：{e}"))?
        .with_intra_threads(
            std::thread::available_parallelism()
                .map(|n| (n.get() / 2).clamp(1, 4))
                .unwrap_or(2),
        )
        .map_err(|e| format!("设置{label}线程数失败：{e}"))?
        .commit_from_file(path)
        .map_err(|e| format!("加载{label}失败（{}）：{e}", path.display()))
}

fn read_vocoder_meta(session: &Session, spec: &MatchaTts) -> Result<VocoderMeta, String> {
    let meta = session
        .metadata()
        .map_err(|e| format!("读取声码器元数据失败：{e}"))?;
    let get = |key: &str| {
        meta.custom(key)
            .and_then(|v| v.trim().parse::<i64>().ok())
    };
    Ok(VocoderMeta {
        n_fft: get("n_fft").unwrap_or(1024).max(16) as usize,
        hop_length: get("hop_length")
            .unwrap_or(spec.hop_length as i64)
            .max(1) as usize,
        win_length: get("win_length").unwrap_or(1024).max(1) as usize,
        center: get("center").unwrap_or(1) != 0,
        normalized: get("normalized").unwrap_or(0) != 0,
        sample_rate: get("sample_rate")
            .unwrap_or(spec.sample_rate as i64)
            .max(1) as u32,
    })
}

fn verify_sha256(path: &Path, expected: Option<&str>, label: &str) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if !path.is_file() {
        return Err(format!("{label}文件不存在：{}", path.display()));
    }
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("读取{label}失败（{}）：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取{label}失败（{}）：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!(
            "{label}校验不通过：清单写的是 {expected}，文件实际是 {actual}。\
             模型可能被改动或下载不完整，请重新获取。"
        ));
    }
    Ok(())
}

fn read_tokens(path: &Path) -> Result<Tokens, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("读取音素表失败（{}）：{e}", path.display()))?;
    let mut str2id = HashMap::new();
    let mut char2id = HashMap::new();
    for (line_no, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let (sym, id) = match parts.as_slice() {
            [one] => match one.parse::<i64>() {
                Ok(id) => (" ", id),
                Err(_) => {
                    return Err(format!("音素表第 {} 行格式不对：{line}", line_no + 1));
                }
            },
            [sym, id] => {
                let id = id
                    .parse::<i64>()
                    .map_err(|_| format!("音素表第 {} 行 id 不是数字：{line}", line_no + 1))?;
                (*sym, id)
            }
            _ => {
                return Err(format!("音素表第 {} 行格式不对：{line}", line_no + 1));
            }
        };
        str2id.insert(sym.to_string(), id);
        let mut chars = sym.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            char2id.entry(c).or_insert(id);
        }
    }
    if str2id.is_empty() {
        return Err("音素表是空的。".into());
    }
    Ok(Tokens { str2id, char2id })
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11FF
            | 0x2E80..=0xA4CF
            | 0xA840..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF65..=0xFFDC
            | 0x20000..=0x2FFFF
    )
}

fn is_lexicon_word_char(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c as u32,
            0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
        )
}

fn normalize_lexicon_key(s: &str) -> String {
    s.to_lowercase()
}

fn is_sentence_boundary(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '。' | '！' | '？')
}

fn is_chunk_boundary(c: char) -> bool {
    is_sentence_boundary(c) || matches!(c, ',' | ';' | ':' | '，' | '；' | '：')
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0c}' | '\u{0b}')
}

fn is_sentence_punctuation(c: char) -> bool {
    matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
}

fn count_lexicon_phrase_words(key: &str) -> usize {
    let mut count = 0usize;
    let mut in_run = false;
    for c in key.chars() {
        if is_lexicon_word_char(c) && !is_cjk(c) {
            if !in_run {
                in_run = true;
                count += 1;
            }
        } else {
            in_run = false;
            count += 1;
        }
    }
    count
}

fn parse_lexicon_file(path: &Path) -> Result<Lexicons, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("读取发音词典失败（{}）：{e}", path.display()))?;
    let mut str_lex: HashMap<String, Vec<String>> = HashMap::new();
    let mut ipa_lex: HashMap<String, Vec<char>> = HashMap::new();
    let mut max_phrase_len = 1usize;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key_raw, phones_raw) = match line.split_once("||") {
            Some((k, p)) => (k.trim().to_string(), p.trim().to_string()),
            None => {
                let mut ws = line.split_whitespace();
                let Some(k) = ws.next() else { continue };
                let rest = ws.collect::<Vec<_>>().join(" ");
                (k.to_string(), rest)
            }
        };
        let key = normalize_lexicon_key(&key_raw);
        let phones: Vec<String> = phones_raw.split_whitespace().map(str::to_string).collect();
        if key.is_empty() || phones.is_empty() {
            continue;
        }
        max_phrase_len = max_phrase_len.max(count_lexicon_phrase_words(&key));

        let mut split_phones: Vec<String> = Vec::new();
        for p in &phones {
            let chars: Vec<char> = p.chars().collect();
            let keep = chars.len() <= 1
                || chars
                    .last()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false);
            if keep {
                split_phones.push(p.clone());
            } else {
                for c in chars {
                    split_phones.push(c.to_string());
                }
            }
        }
        let has_multi_char = split_phones.iter().any(|p| p.chars().count() != 1);
        if has_multi_char {
            str_lex.insert(key, split_phones);
        } else {
            ipa_lex.insert(
                key,
                split_phones
                    .into_iter()
                    .filter_map(|p| p.chars().next())
                    .collect(),
            );
        }
    }
    if str_lex.is_empty() && ipa_lex.is_empty() {
        return Err("发音词典是空的，或格式不对。".into());
    }
    Ok(Lexicons {
        str: str_lex,
        ipa: ipa_lex,
        max_phrase_len: max_phrase_len.max(1),
    })
}

// ── 文本前端 ─────────────────────────────────────────────────────────────

fn replace_punctuations(s: &str) -> String {
    let replacements: [(&str, &str); 9] = [
        ("，", ","),
        ("、", ","),
        ("；", ";"),
        ("：", ","),
        (":", ","),
        ("。", "."),
        ("？", "?"),
        ("！", "!"),
        ("…", "..."),
    ];
    let mut result = s.to_string();
    for (from, to) in replacements {
        if result.contains(from) {
            result = result.replace(from, to);
        }
    }
    result
}

fn split_by_all_punctuation(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        cur.push(c);
        if is_chunk_boundary(c) {
            let piece = cur.trim();
            if !piece.is_empty() {
                out.push(piece.to_string());
            }
            cur.clear();
        }
    }
    let piece = cur.trim();
    if !piece.is_empty() {
        out.push(piece.to_string());
    }
    out
}

fn count_words(text: &str) -> usize {
    let mut count = 0usize;
    let mut in_word = false;
    for c in text.chars() {
        if is_cjk(c) || is_sentence_boundary(c) {
            count += 1;
            in_word = false;
        } else if is_space(c) || matches!(c, ',' | ';' | ':' | '，' | '；' | '：') {
            in_word = false;
        } else if !in_word {
            count += 1;
            in_word = true;
        }
    }
    count
}

fn merge_short_sentences_by_words(sentences: &[String], min_words: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut buffer = String::new();
    for s in sentences {
        let piece = s.trim();
        if piece.is_empty() {
            continue;
        }
        buffer.push_str(piece);
        if count_words(&buffer) >= min_words {
            out.push(buffer.trim().to_string());
            buffer.clear();
        }
    }
    if !buffer.trim().is_empty() {
        out.push(buffer.trim().to_string());
    }
    out
}

fn split_long_sentence_by_words(sentence: &str, max_words: usize) -> Vec<String> {
    if max_words == 0 {
        return Vec::new();
    }
    let trimmed = sentence.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut word_count = 0usize;
        let mut in_word = false;
        let mut end = start;
        for i in start..chars.len() {
            let c = chars[i];
            if is_cjk(c) || is_sentence_boundary(c) {
                word_count += 1;
                in_word = false;
            } else if is_space(c) || matches!(c, ',' | ';' | ':' | '，' | '；' | '：') {
                in_word = false;
            } else if !in_word {
                word_count += 1;
                in_word = true;
            }
            if word_count > max_words {
                break;
            }
            end = i + 1;
        }
        if end >= chars.len() {
            let piece: String = chars[start..].iter().collect();
            let piece = piece.trim();
            if !piece.is_empty() {
                out.push(piece.to_string());
            }
            break;
        }
        let mut split_pos = end;
        let mut found = false;
        for i in (start + 1..=end).rev() {
            let c = chars[i - 1];
            if is_space(c) {
                split_pos = i - 1;
                found = true;
                break;
            }
            if is_chunk_boundary(c) {
                split_pos = i;
                found = true;
                break;
            }
        }
        if !found || split_pos <= start {
            split_pos = end;
        }
        let piece: String = chars[start..split_pos].iter().collect();
        let piece = piece.trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        start = split_pos;
        while start < chars.len() && is_space(chars[start]) {
            start += 1;
        }
    }
    out
}

struct OovLog {
    skipped: Vec<String>,
}

impl OovLog {
    fn new() -> Self {
        Self {
            skipped: Vec::new(),
        }
    }

    fn note(&mut self, item: &str) {
        if self.skipped.len() < 8 && !self.skipped.iter().any(|s| s == item) {
            self.skipped.push(item.to_string());
        }
    }
}

fn convert_phones(phones: &[String], tokens: &Tokens, oov: &mut OovLog) -> Vec<i64> {
    let mut ids = Vec::new();
    for p in phones {
        if let Some(id) = tokens.str2id.get(p) {
            ids.push(*id);
        } else {
            oov.note(p);
        }
    }
    ids
}

fn convert_ipa(phones: &[char], tokens: &Tokens, oov: &mut OovLog) -> Vec<i64> {
    let mut ids = Vec::new();
    for c in phones {
        if let Some(id) = tokens.char2id.get(c) {
            ids.push(*id);
        } else {
            oov.note(&c.to_string());
        }
    }
    ids
}

fn tokenize_sentence(
    text: &str,
    tokens: &Tokens,
    lexicon: &Lexicons,
    oov: &mut OovLog,
) -> Vec<i64> {
    // 切词：空白作为单独的 " " token；ASCII 标点和每个 CJK 字单独成 token；
    // 其余连续字符合成一个英文/数字词。
    let chars: Vec<char> = text.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut run = String::new();
    let mut in_word = false;
    for &c in &chars {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if in_word {
                    words.push(std::mem::take(&mut run));
                    in_word = false;
                }
                words.push(" ".to_string());
            }
            _ if is_sentence_punctuation(c) || is_cjk(c) => {
                if in_word {
                    words.push(std::mem::take(&mut run));
                    in_word = false;
                }
                words.push(c.to_string());
            }
            _ => {
                if !in_word {
                    in_word = true;
                }
                run.push(c);
            }
        }
    }
    if in_word {
        words.push(run);
    }
    if words.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<i64> = Vec::new();
    let mut i = 0usize;
    let n = words.len();
    while i < n {
        if words[i] == " " {
            // 空白只用来切词，不送进声学模型。tokens.txt 里的空格 token
            // 会被模型念成多余的一声，中文句子里的空格（例如「我是 旁白」）
            // 不应该变成发音。
            i += 1;
            continue;
        }
        let w = &words[i];
        let mut wchars = w.chars();
        if let (Some(c), None) = (wchars.next(), wchars.next()) {
            if is_sentence_punctuation(c) {
                if let Some(id) = tokens.str2id.get(w) {
                    out.push(*id);
                }
                i += 1;
                continue;
            }
        }

        let mut found = false;
        let max_try = lexicon.max_phrase_len.min(n - i);
        for len in (1..=max_try).rev() {
            let mut phrase = String::new();
            for j in i..i + len {
                let prev_is_cjk = phrase.chars().last().map(is_cjk).unwrap_or(false);
                let curr_is_cjk = words[j].chars().next().map(is_cjk).unwrap_or(false);
                if j > i && !(prev_is_cjk && curr_is_cjk) {
                    phrase.push(' ');
                }
                phrase.push_str(&normalize_lexicon_key(&words[j]));
            }
            if let Some(phones) = lexicon.str.get(&phrase) {
                let ids = convert_phones(phones, tokens, oov);
                out.extend(ids);
                i += len;
                found = true;
                break;
            }
            if let Some(phones) = lexicon.ipa.get(&phrase) {
                let ids = convert_ipa(phones, tokens, oov);
                out.extend(ids);
                i += len;
                found = true;
                break;
            }
        }
        if found {
            continue;
        }

        if w.chars().any(is_cjk) {
            for ch in w.chars() {
                let key = normalize_lexicon_key(&ch.to_string());
                if let Some(phones) = lexicon.str.get(&key) {
                    let ids = convert_phones(phones, tokens, oov);
                    out.extend(ids);
                } else if let Some(phones) = lexicon.ipa.get(&key) {
                    let ids = convert_ipa(phones, tokens, oov);
                    out.extend(ids);
                } else {
                    oov.note(&ch.to_string());
                }
            }
        } else if w.contains('-') {
            for part in w.split('-').map(str::trim).filter(|p| !p.is_empty()) {
                let key = normalize_lexicon_key(part);
                if let Some(phones) = lexicon.str.get(&key) {
                    let ids = convert_phones(phones, tokens, oov);
                    out.extend(ids);
                } else if let Some(phones) = lexicon.ipa.get(&key) {
                    let ids = convert_ipa(phones, tokens, oov);
                    out.extend(ids);
                } else {
                    oov.note(part);
                }
            }
        } else {
            oov.note(w);
        }
        i += 1;
    }
    out
}

fn text_to_ids(
    text: &str,
    tokens: &Tokens,
    lexicon: &Lexicons,
    meta: &ModelMeta,
) -> Result<(Vec<i64>, Vec<String>), String> {
    let normalized = replace_punctuations(text);
    let sentences = split_by_all_punctuation(&normalized);
    if sentences.is_empty() {
        return Err("文本里没有可以合成的句子。".into());
    }
    let merged = merge_short_sentences_by_words(&sentences, 5);
    let mut final_chunks: Vec<String> = Vec::new();
    for s in &merged {
        final_chunks.extend(split_long_sentence_by_words(s, 20));
    }
    // 纯标点的小块合并进上一句，避免单独合成一个标点。
    let mut chunks: Vec<String> = Vec::new();
    for s in final_chunks {
        let trimmed = s.trim();
        let all_punct = !trimmed.is_empty()
            && trimmed
                .chars()
                .all(|c| matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | ' '));
        if all_punct && !chunks.is_empty() {
            chunks.last_mut().unwrap().push_str(trimmed);
        } else {
            chunks.push(trimmed.to_string());
        }
    }

    let mut oov = OovLog::new();
    let mut all_ids: Vec<i64> = Vec::new();
    for chunk in &chunks {
        let mut ids = tokenize_sentence(chunk, tokens, lexicon, &mut oov);
        if ids.is_empty() {
            continue;
        }
        // 句尾标点如果没被 token 化，补一个标点 token。
        if let Some(last) = chunk.trim().chars().last() {
            if is_sentence_punctuation(last) {
                if let Some(id) = tokens.str2id.get(&last.to_string()) {
                    if ids.last() != Some(id) {
                        ids.push(*id);
                    }
                }
            }
        }
        if meta.add_blank {
            let mut with_blank = vec![meta.pad_id; ids.len() * 2 + 1];
            for (k, id) in ids.into_iter().enumerate() {
                with_blank[k * 2 + 1] = id;
            }
            all_ids.extend(with_blank);
        } else {
            all_ids.extend(ids);
        }
    }

    let warnings = if oov.skipped.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "发音词典里找不到这些字/词，已跳过：{}",
            oov.skipped.join("、")
        )]
    };
    Ok((all_ids, warnings))
}

// ── 推理 ─────────────────────────────────────────────────────────────────

fn run_model(loaded: &mut Loaded, ids: &[i64], speed: f32) -> Result<Vec<f32>, String> {
    let len = ids.len() as i64;
    let noise_scale = 1.0f32;
    let length_scale = if (speed - 1.0).abs() > f32::EPSILON && speed > 0.0 {
        1.0 / speed
    } else {
        1.0f32
    };

    let input_names = loaded.acoustic_inputs.clone();
    let mut feeds: Vec<(&str, SessionInputValue<'_>)> = Vec::new();
    for name in &input_names {
        match name.as_str() {
            "x" => {
                let t = Tensor::<i64>::from_array((vec![1i64, len], ids.to_vec()))
                    .map_err(|e| format!("构造 x 张量失败：{e}"))?;
                feeds.push((name.as_str(), t.into()));
            }
            "x_length" => {
                let t = Tensor::<i64>::from_array((vec![1i64], vec![len]))
                    .map_err(|e| format!("构造 x_length 张量失败：{e}"))?;
                feeds.push((name.as_str(), t.into()));
            }
            "noise_scale" => {
                let t = Tensor::<f32>::from_array((vec![1i64], vec![noise_scale]))
                    .map_err(|e| format!("构造 noise_scale 张量失败：{e}"))?;
                feeds.push((name.as_str(), t.into()));
            }
            "length_scale" => {
                let t = Tensor::<f32>::from_array((vec![1i64], vec![length_scale]))
                    .map_err(|e| format!("构造 length_scale 张量失败：{e}"))?;
                feeds.push((name.as_str(), t.into()));
            }
            "scales" => {
                let t =
                    Tensor::<f32>::from_array((vec![2i64], vec![noise_scale, length_scale]))
                        .map_err(|e| format!("构造 scales 张量失败：{e}"))?;
                feeds.push((name.as_str(), t.into()));
            }
            "sid" => {
                let t = Tensor::<i64>::from_array((vec![1i64], vec![0i64]))
                    .map_err(|e| format!("构造 sid 张量失败：{e}"))?;
                feeds.push((name.as_str(), t.into()));
            }
            other => {
                return Err(format!(
                    "声学模型有未知输入「{other}」，这个插件和当前 Kivai 版本不兼容。"
                ));
            }
        }
    }

    let outputs = loaded
        .acoustic
        .run(feeds)
        .map_err(|e| format!("声学模型推理失败：{e}"))?;
    if outputs.len() == 0 {
        return Err("声学模型没有返回任何输出。".into());
    }
    let (shape, data) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("读取声学模型输出失败：{e}"))?;
    let shape: Vec<i64> = shape.to_vec();
    let data: Vec<f32> = data.to_vec();
    drop(outputs);

    if !loaded.meta.need_vocoder {
        return Ok(data);
    }
    let vocoder = loaded
        .vocoder
        .as_mut()
        .ok_or_else(|| "声学模型需要声码器，但插件没有提供。".to_string())?;
    let vm = loaded
        .vocoder_meta
        .ok_or_else(|| "声码器元数据缺失。".to_string())?;

    let mel_input = Tensor::<f32>::from_array((shape.clone(), data))
        .map_err(|e| format!("构造声码器输入失败：{e}"))?;
    let feed_name = loaded.vocoder_input.clone();
    let vfeeds: Vec<(&str, SessionInputValue<'_>)> = vec![(feed_name.as_str(), mel_input.into())];
    let voutputs = vocoder
        .run(vfeeds)
        .map_err(|e| format!("声码器推理失败：{e}"))?;
    if voutputs.len() < 3 {
        return Err(format!(
            "声码器输出数量不对（需要 mag/x/y 三路，实际 {} 路）。",
            voutputs.len()
        ));
    }
    let (mag_shape, mag) = voutputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("读取声码器 mag 输出失败：{e}"))?;
    let mag_shape: Vec<i64> = mag_shape.to_vec();
    if mag_shape.len() != 3 || mag_shape[0] != 1 {
        return Err(format!("声码器输出形状不支持：{mag_shape:?}"));
    }
    let bins = mag_shape[1] as usize;
    let frames = mag_shape[2] as usize;
    let (x_shape, x_data) = voutputs[1]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("读取声码器 x 输出失败：{e}"))?;
    let x_shape: Vec<i64> = x_shape.to_vec();
    if x_shape != mag_shape {
        return Err("声码器 x 输出形状和 mag 不一致。".into());
    }
    let x_data = x_data.to_vec();
    let (y_shape, y_data) = voutputs[2]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("读取声码器 y 输出失败：{e}"))?;
    let y_shape: Vec<i64> = y_shape.to_vec();
    if y_shape != mag_shape {
        return Err("声码器 y 输出形状和 mag 不一致。".into());
    }
    let y_data = y_data.to_vec();
    let mag_data = mag.to_vec();
    drop(voutputs);

    let mut real = vec![0f32; frames * bins];
    let mut imag = vec![0f32; frames * bins];
    for frame in 0..frames {
        for bin in 0..bins {
            let m = mag_data[bin * frames + frame];
            real[frame * bins + bin] = m * x_data[bin * frames + frame];
            imag[frame * bins + bin] = m * y_data[bin * frames + frame];
        }
    }
    istft(&real, &imag, bins, frames, vm)
}

// ── Vocos iSTFT（对齐 kaldi-native-fbank）────────────────────────────────

fn hann_window(length: usize) -> Vec<f32> {
    let a = std::f64::consts::TAU / length.max(1) as f64;
    (0..length)
        .map(|i| (0.5 - 0.5 * (a * i as f64).cos()) as f32)
        .collect()
}

fn istft(
    real: &[f32],
    imag: &[f32],
    bins: usize,
    frames: usize,
    meta: VocoderMeta,
) -> Result<Vec<f32>, String> {
    let n_fft = meta.n_fft;
    let hop = meta.hop_length;
    if bins != n_fft / 2 + 1 {
        return Err(format!(
            "声码器频谱 bin 数（{bins}）和 n_fft（{n_fft}）对不上。"
        ));
    }
    if n_fft < 2 || !n_fft.is_power_of_two() {
        return Err(format!("声码器 n_fft={n_fft} 不是 2 的幂，当前不支持。"));
    }
    let mut window = hann_window(meta.win_length);
    // 和 kaldi-native-fbank 的 FeatureWindowFunction::Apply 一致：窗只作用在
    // 前 win_length 个采样，超出部分按增益 1 处理（不乘 0）。
    window.resize(n_fft, 1.0);

    let num_samples = n_fft + (frames.saturating_sub(1)) * hop;
    let mut samples = vec![0f32; num_samples];
    let mut denom = vec![0f32; num_samples];

    let mut re = vec![0f64; n_fft];
    let mut im = vec![0f64; n_fft];
    let scale = if meta.normalized {
        (n_fft as f64).sqrt()
    } else {
        1.0
    };

    // 每帧的频谱先补全共轭对称的另一半，再做逆 FFT。
    let mut sr = vec![0f64; n_fft];
    let mut si = vec![0f64; n_fft];

    for frame in 0..frames {
        let base = frame * bins;
        for k in 0..=n_fft / 2 {
            let r = if k < bins {
                real[base + k] as f64 * scale
            } else {
                0.0
            };
            let i = if k < bins {
                imag[base + k] as f64 * scale
            } else {
                0.0
            };
            sr[k] = r;
            si[k] = i;
            if k > 0 && k < n_fft / 2 {
                sr[n_fft - k] = r;
                si[n_fft - k] = -i;
            }
        }
        re.copy_from_slice(&sr);
        im.copy_from_slice(&si);
        ifft_radix2(&mut re, &mut im);

        let start = frame * hop;
        for i in 0..n_fft {
            let w = window[i];
            let v = (re[i] / n_fft as f64) as f32;
            samples[start + i] += v * w;
            denom[start + i] += w * w;
        }
    }

    let mut out: Vec<f32> = samples
        .iter()
        .zip(denom.iter())
        .map(|(s, d)| if *d != 0.0 { s / d } else { 0.0 })
        .collect();
    if meta.center && out.len() > n_fft {
        out = out[n_fft / 2..out.len() - n_fft / 2].to_vec();
    }
    Ok(out)
}

/// 原地基 2 逆 FFT（未归一化，符号 +），长度必须是 2 的幂。
fn ifft_radix2(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let ang = std::f64::consts::TAU / len as f64;
        let wlen_r = ang.cos();
        let wlen_i = ang.sin();
        let mut i = 0usize;
        while i < n {
            let mut wr = 1.0f64;
            let mut wi = 0.0f64;
            for k in 0..len / 2 {
                let u_r = re[i + k];
                let u_i = im[i + k];
                let v_r = re[i + k + len / 2] * wr - im[i + k + len / 2] * wi;
                let v_i = re[i + k + len / 2] * wi + im[i + k + len / 2] * wr;
                re[i + k] = u_r + v_r;
                im[i + k] = u_i + v_i;
                re[i + k + len / 2] = u_r - v_r;
                im[i + k + len / 2] = u_i - v_i;
                let next_wr = wr * wlen_r - wi * wlen_i;
                let next_wi = wr * wlen_i + wi * wlen_r;
                wr = next_wr;
                wi = next_wi;
            }
            i += len;
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lexicon() -> Lexicons {
        let mut str_lex = HashMap::new();
        str_lex.insert("你".to_string(), vec!["ni3".to_string()]);
        str_lex.insert("好".to_string(), vec!["hao3".to_string()]);
        str_lex.insert(
            "你好".to_string(),
            vec!["ni3".to_string(), "hao3".to_string()],
        );
        str_lex.insert("hello".to_string(), vec!["hh".to_string(), "el".to_string()]);
        str_lex.insert(
            "中国".to_string(),
            vec!["zhong1".to_string(), "guo2".to_string()],
        );
        Lexicons {
            str: str_lex,
            ipa: HashMap::new(),
            max_phrase_len: 3,
        }
    }

    fn test_tokens() -> Tokens {
        let mut str2id = HashMap::new();
        for (i, t) in ["ni3", "hao3", "zhong1", "guo2", "hh", "el", " "]
            .iter()
            .enumerate()
        {
            str2id.insert(t.to_string(), i as i64 + 1);
        }
        for (i, p) in [",", ".", "!", "?", ";", ":"].iter().enumerate() {
            str2id.insert(p.to_string(), 100 + i as i64);
        }
        let char2id = str2id
            .iter()
            .filter_map(|(k, v)| {
                let mut it = k.chars();
                match (it.next(), it.next()) {
                    (Some(c), None) => Some((c, *v)),
                    _ => None,
                }
            })
            .collect();
        Tokens { str2id, char2id }
    }

    #[test]
    fn punctuation_is_replaced_and_split() {
        assert_eq!(replace_punctuations("你好，世界。"), "你好,世界.");
        let s = split_by_all_punctuation("你好,世界.再见!");
        assert_eq!(s, vec!["你好,", "世界.", "再见!"]);
    }

    #[test]
    fn short_sentences_are_merged_and_long_ones_split() {
        // 词数按汉字和英文词计，标点只断词不计数；「世界.」的句号算 1 个。
        let merged =
            merge_short_sentences_by_words(&["你好,", "世界.", "再见!"].map(String::from), 3);
        assert_eq!(merged, vec!["你好,世界.", "再见!"]);
        let chunks = split_long_sentence_by_words("一二三四五六七八九十", 5);
        assert_eq!(chunks, vec!["一二三四五", "六七八九十"]);
    }

    #[test]
    fn longest_match_prefers_phrase_and_normalizes_ascii() {
        let lex = test_lexicon();
        let tok = test_tokens();
        let mut oov = OovLog::new();
        let ids = tokenize_sentence("你好hello", &tok, &lex, &mut oov);
        assert_eq!(ids, vec![1, 2, 5, 6]);
        let ids = tokenize_sentence("中国", &tok, &lex, &mut oov);
        assert_eq!(ids, vec![3, 4]);
    }

    #[test]
    fn whitespace_is_a_boundary_not_a_spoken_token() {
        let lex = test_lexicon();
        let tok = test_tokens();
        let mut oov = OovLog::new();
        let ids = tokenize_sentence("你好 中国", &tok, &lex, &mut oov);
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    #[test]
    fn oov_chars_are_reported_and_skipped() {
        let lex = test_lexicon();
        let tok = test_tokens();
        let mut oov = OovLog::new();
        let ids = tokenize_sentence("你好呀", &tok, &lex, &mut oov);
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(oov.skipped, vec!["呀"]);
    }

    #[test]
    fn add_blank_interleaves_pad_id() {
        let tokens = test_tokens();
        let lex = test_lexicon();
        let meta = ModelMeta {
            sample_rate: 16000,
            pad_id: 9,
            add_blank: true,
            need_vocoder: true,
        };
        let (ids, _) = text_to_ids("你好", &tokens, &lex, &meta).unwrap();
        assert_eq!(ids[0], 9);
        assert_eq!(*ids.last().unwrap(), 9);
        assert!(ids.len() >= 5);
    }

    #[test]
    fn zh_en_metadata_disables_add_blank() {
        let tokens = test_tokens();
        let lex = test_lexicon();
        let meta = ModelMeta {
            sample_rate: 16000,
            pad_id: 0,
            add_blank: false,
            need_vocoder: true,
        };
        let (ids, _) = text_to_ids("你好", &tokens, &lex, &meta).unwrap();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    fn hann_window_matches_periodic_definition() {
        let w = hann_window(4);
        assert!((w[0] - 0.0).abs() < 1e-6);
        assert!((w[1] - 0.5).abs() < 1e-6);
        assert!((w[2] - 1.0).abs() < 1e-6);
        assert!((w[3] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn inverse_fft_round_trips_simple_tone() {
        let n = 8usize;
        let mut re = vec![0f64; n];
        let mut im = vec![0f64; n];
        // ifft_radix2 本身未归一化：bin 0 为 n 时输出每个样本都是 n，调用方再除以 n。
        re[0] = n as f64;
        ifft_radix2(&mut re, &mut im);
        for v in &re {
            assert!((v - n as f64).abs() < 1e-9);
            assert!((v / n as f64 - 1.0).abs() < 1e-9);
        }
    }
}
