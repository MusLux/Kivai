//! MOSS-TTS-Nano 本地配音引擎（宿主内实现）。
//!
//! 对齐官方 `browser_poc_manifest.json` / `tts_browser_onnx_meta.json` /
//! `codec_browser_onnx_meta.json` 的固定采样路径：
//! 1. SentencePiece 分词（[`super::moss_tokenizer`]）；
//! 2. 按官方语音克隆模板拼 17 宽输入行，`prefill` 取最后 `global_hidden`；
//! 3. `local_fixed_sampled_frame` 逐帧采样，`decode_step` 更新全局 KV cache，
//!    直到 `should_continue = 0` 或 `max_new_frames`；
//! 4. `codec_decode_full` 整段解码，按块拼接并插入官方 0.40 s / 0.24 s 停顿，
//!    输出 48 kHz 立体声 16-bit PCM WAV。
//!
//! 模型文件名、SHA-256、token id、码本大小、提示模板、图 I/O 名字和采样参数
//! 全部从插件清单和 meta 文件读取；这里不写死具体模型资产，也不做流式解码、
//! 本地采样回退分支或语速缩放。

use super::audio;
use super::engine::{LocalTtsEngine, SynthAudio, SynthRequest};
use super::moss_meta::{
    parse_codec_meta, parse_prompt_manifest, parse_tts_meta, CodecMeta, PromptManifest,
    PromptTemplates, TtsMeta, TtsModelConfig, MOSS_MAX_TEXT_TOKENS, MOSS_SAMPLE_RATE,
};
use super::moss_tokenizer::Tokenizer;
use crate::deep::extension::manifest::{MossTts, TtsVoice};
use crate::media::speech::SpeechFormat;
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const DEFAULT_RNG_SEED: u64 = 1234;
const PAUSE_SHORT_SECONDS: f64 = 0.40;
const PAUSE_LONG_SECONDS: f64 = 0.24;

pub struct MossEngine {
    spec: MossTts,
    root: PathBuf,
    loaded: Mutex<Option<Loaded>>,
}

impl MossEngine {
    pub fn new(spec: MossTts, root: PathBuf) -> Self {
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

impl LocalTtsEngine for MossEngine {
    fn synthesize(&self, req: &SynthRequest) -> Result<SynthAudio, String> {
        let text = req.text.trim();
        if text.is_empty() {
            return Err("要合成的文本是空的。".into());
        }
        // 音色集合 = 清单里的内置音色 + 包内 voices/ 里的克隆音色。
        // 每次都从磁盘现读，界面里新加/删掉的克隆音色不用重载模型就生效。
        let voice = super::voice_store::merged_with_builtin(
            &self.spec.voices,
            self.spec.voice_clone,
            &self.root,
        )
            .into_iter()
            .find(|(voice, _)| voice.id == req.voice)
            .map(|(voice, _)| voice)
            .ok_or_else(|| {
                format!(
                    "本地 MOSS 配音插件的音色里没有「{}」。",
                    req.voice
                )
            })?;
        let mut guard = self.ensure_loaded()?;
        let loaded = guard.as_mut().expect("刚载入过");
        synthesize_text(loaded, &voice, &self.root, text)
    }

    fn supports_speed(&self) -> bool {
        false
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(600)
    }

    fn idle_ttl(&self) -> Option<Duration> {
        Some(Duration::from_secs(300))
    }
}

struct Loaded {
    meta: TtsMeta,
    codec_meta: CodecMeta,
    manifest: PromptManifest,
    tokenizer: Tokenizer,
    prefill: Session,
    decode_step: Session,
    local_fixed: Session,
    codec_encode: Session,
    codec_decode: Session,
    /// 参考音频编码结果缓存：音色 id → `[frames][n_vq]`。
    reference_codes: HashMap<String, Vec<Vec<i32>>>,
}

// ── 加载与校验 ────────────────────────────────────────────────────────────

fn load(spec: &MossTts, root: &Path) -> Result<Loaded, String> {
    let assets: [(&str, &str, &str); 13] = [
        ("ttsMeta", &spec.tts_meta, "TTS 图描述"),
        ("codecMeta", &spec.codec_meta, "Codec 图描述"),
        ("promptManifest", &spec.prompt_manifest, "提示清单"),
        ("tokenizer", &spec.tokenizer, "分词器"),
        ("prefill", &spec.prefill, "Prefill 模型"),
        ("decodeStep", &spec.decode_step, "Decode 模型"),
        (
            "localFixedSampledFrame",
            &spec.local_fixed_sampled_frame,
            "固定采样模型",
        ),
        ("globalData", &spec.global_data, "全局权重"),
        ("localData", &spec.local_data, "Local 权重"),
        ("codecEncode", &spec.codec_encode, "Codec 编码模型"),
        ("codecEncodeData", &spec.codec_encode_data, "Codec 编码权重"),
        ("codecDecode", &spec.codec_decode, "Codec 解码模型"),
        ("codecDecodeData", &spec.codec_decode_data, "Codec 解码权重"),
    ];
    for (key, rel, label) in assets {
        let path = root.join(rel);
        if !path.is_file() {
            return Err(format!(
                "{label}文件不存在：{}（当前变体：{}）",
                path.display(),
                spec.variant
            ));
        }
        verify_sha256(&path, spec.sha256.get(key).map(String::as_str), label)?;
    }
    for voice in &spec.voices {
        if let Some(rel) = &voice.reference_audio {
            let key = format!("voice:{}", voice.id);
            let path = root.join(rel);
            verify_sha256(
                &path,
                spec.sha256.get(&key).map(String::as_str),
                &format!("音色「{}」的参考音频", voice.label),
            )?;
        }
    }

    let read = |rel: &str, label: &str| -> Result<Vec<u8>, String> {
        let path = root.join(rel);
        std::fs::read(&path)
            .map_err(|e| format!("读取{label}失败（{}）：{e}", path.display()))
    };

    let tts_meta = parse_tts_meta(&read(&spec.tts_meta, "TTS 图描述")?)
        .map_err(|e| format!("解析 ttsMeta「{}」失败：{e}", spec.tts_meta))?;
    let codec_meta = parse_codec_meta(&read(&spec.codec_meta, "Codec 图描述")?)
        .map_err(|e| format!("解析 codecMeta「{}」失败：{e}", spec.codec_meta))?;
    let manifest = parse_prompt_manifest(
        &read(&spec.prompt_manifest, "提示清单")?,
        &tts_meta,
        &codec_meta,
    )
    .map_err(|e| format!("解析 promptManifest「{}」失败：{e}", spec.prompt_manifest))?;
    let tokenizer = Tokenizer::from_bytes(&read(&spec.tokenizer, "分词器")?)
        .map_err(|e| format!("解析分词器「{}」失败：{e}", spec.tokenizer))?;

    let env = crate::embedding::builtin::voice_environment().map_err(|e| e.to_string())?;
    let prefill_path = root.join(&spec.prefill);
    let decode_path = root.join(&spec.decode_step);
    let local_path = root.join(&spec.local_fixed_sampled_frame);
    let global_data_path = root.join(&spec.global_data);
    let local_data_path = root.join(&spec.local_data);
    let encode_path = root.join(&spec.codec_encode);
    let encode_data_path = root.join(&spec.codec_encode_data);
    let decode_codec_path = root.join(&spec.codec_decode);
    let decode_data_path = root.join(&spec.codec_decode_data);

    let prefill = load_session(
        env,
        &prefill_path,
        "Prefill 模型",
        Some(&global_data_path),
    )?;
    validate_prefill_io(&prefill, &tts_meta)?;

    let decode_step = load_session(
        env,
        &decode_path,
        "Decode 模型",
        Some(&global_data_path),
    )?;
    validate_decode_io(&decode_step, &tts_meta)?;

    let local_fixed = load_session(
        env,
        &local_path,
        "固定采样模型",
        Some(&local_data_path),
    )?;
    validate_local_fixed_io(&local_fixed, &tts_meta)?;

    let codec_encode = load_session(
        env,
        &encode_path,
        "Codec 编码模型",
        Some(&encode_data_path),
    )?;
    validate_codec_encode_io(&codec_encode, &codec_meta)?;

    let codec_decode = load_session(
        env,
        &decode_codec_path,
        "Codec 解码模型",
        Some(&decode_data_path),
    )?;
    validate_codec_decode_io(&codec_decode, &codec_meta)?;

    Ok(Loaded {
        meta: tts_meta,
        codec_meta,
        manifest,
        tokenizer,
        prefill,
        decode_step,
        local_fixed,
        codec_encode,
        codec_decode,
        reference_codes: HashMap::new(),
    })
}

fn load_session(
    env: &'static ort::environment::Environment,
    path: &Path,
    label: &str,
    data_path: Option<&Path>,
) -> Result<Session, String> {
    let result = Session::builder(env)
        .map_err(|e| format!("创建{label}会话失败：{e}"))?
        .with_intra_threads(
            std::thread::available_parallelism()
                .map(|n| (n.get() / 2).clamp(1, 4))
                .unwrap_or(2),
        )
        .map_err(|e| format!("设置{label}线程数失败：{e}"))?
        .commit_from_file(path);
    result.map_err(|e| match data_path {
        Some(data) => format!(
            "加载{label}失败（{}）：{e}。请确认同目录的外部权重文件存在且完整：{}；必要时重新安装插件包。",
            path.display(),
            data.display()
        ),
        None => format!("加载{label}失败（{}）：{e}", path.display()),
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

// ── 图接口检查 ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum DtypeKind {
    Float32,
    Int32,
    IntOrBool,
}

fn dtype_matches(dtype: &ValueType, kind: DtypeKind) -> bool {
    let Some(ty) = dtype.tensor_type() else {
        return false;
    };
    match kind {
        DtypeKind::Float32 => ty == TensorElementType::Float32,
        DtypeKind::Int32 => ty == TensorElementType::Int32,
        DtypeKind::IntOrBool => matches!(
            ty,
            TensorElementType::Int32
                | TensorElementType::Int64
                | TensorElementType::Bool
                | TensorElementType::Uint8
        ),
    }
}

fn dtype_label(kind: DtypeKind) -> &'static str {
    match kind {
        DtypeKind::Float32 => "Float32",
        DtypeKind::Int32 => "Int32",
        DtypeKind::IntOrBool => "整数或布尔",
    }
}

fn validate_io(
    session: &Session,
    label: &str,
    expected_inputs: &[(String, DtypeKind)],
    expected_outputs: &[(String, DtypeKind)],
) -> Result<(), String> {
    let actual_inputs = session.inputs();
    if actual_inputs.len() != expected_inputs.len() {
        let actual: Vec<&str> = actual_inputs.iter().map(|i| i.name()).collect();
        let expected: Vec<&str> = expected_inputs.iter().map(|(name, _)| name.as_str()).collect();
        return Err(format!(
            "{label}的输入数量和清单对不上：期望 {expected:?}，实际 {actual:?}。这个插件和当前 Kivai 版本不兼容。"
        ));
    }
    for (expected, actual) in expected_inputs.iter().zip(actual_inputs.iter()) {
        if actual.name() != expected.0 {
            return Err(format!(
                "{label}的输入名对不上：期望「{}」，实际是「{}」。这个插件和当前 Kivai 版本不兼容。",
                expected.0,
                actual.name()
            ));
        }
        if !dtype_matches(actual.dtype(), expected.1) {
            return Err(format!(
                "{label}的输入「{}」数据类型不对：期望 {}，实际 {:?}。这个插件和当前 Kivai 版本不兼容。",
                expected.0,
                dtype_label(expected.1),
                actual.dtype()
            ));
        }
    }
    let actual_outputs = session.outputs();
    if actual_outputs.len() != expected_outputs.len() {
        let actual: Vec<&str> = actual_outputs.iter().map(|o| o.name()).collect();
        let expected: Vec<&str> = expected_outputs.iter().map(|(name, _)| name.as_str()).collect();
        return Err(format!(
            "{label}的输出数量和清单对不上：期望 {expected:?}，实际 {actual:?}。这个插件和当前 Kivai 版本不兼容。"
        ));
    }
    for (expected, actual) in expected_outputs.iter().zip(actual_outputs.iter()) {
        if actual.name() != expected.0 {
            return Err(format!(
                "{label}的输出名对不上：期望「{}」，实际是「{}」。这个插件和当前 Kivai 版本不兼容。",
                expected.0,
                actual.name()
            ));
        }
        if !dtype_matches(actual.dtype(), expected.1) {
            return Err(format!(
                "{label}的输出「{}」数据类型不对：期望 {}，实际 {:?}。这个插件和当前 Kivai 版本不兼容。",
                expected.0,
                dtype_label(expected.1),
                actual.dtype()
            ));
        }
    }
    Ok(())
}

fn validate_prefill_io(session: &Session, meta: &TtsMeta) -> Result<(), String> {
    let inputs = vec![
        ("input_ids".to_string(), DtypeKind::Int32),
        ("attention_mask".to_string(), DtypeKind::Int32),
    ];
    let outputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .prefill_output_names
        .iter()
        .map(|name| (name.clone(), DtypeKind::Float32))
        .collect();
    validate_io(session, "Prefill 模型", &inputs, &outputs)
}

fn validate_decode_io(session: &Session, meta: &TtsMeta) -> Result<(), String> {
    let inputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .decode_input_names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let kind = if index < 2 {
                DtypeKind::Int32
            } else {
                DtypeKind::Float32
            };
            (name.clone(), kind)
        })
        .collect();
    let outputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .decode_output_names
        .iter()
        .map(|name| (name.clone(), DtypeKind::Float32))
        .collect();
    validate_io(session, "Decode 模型", &inputs, &outputs)
}

fn validate_local_fixed_io(session: &Session, meta: &TtsMeta) -> Result<(), String> {
    let kind_of = |name: &str| match name {
        "global_hidden" => DtypeKind::Float32,
        "repetition_seen_mask" => DtypeKind::Int32,
        "assistant_random_u" | "audio_random_u" => DtypeKind::Float32,
        _ => DtypeKind::Float32,
    };
    let inputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .local_fixed_sampled_frame_input_names
        .iter()
        .map(|name| (name.clone(), kind_of(name)))
        .collect();
    let outputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .local_fixed_sampled_frame_output_names
        .iter()
        .map(|name| {
            let kind = match name.as_str() {
                "should_continue" | "frame_token_ids" => DtypeKind::IntOrBool,
                _ => DtypeKind::Float32,
            };
            (name.clone(), kind)
        })
        .collect();
    validate_io(session, "固定采样模型", &inputs, &outputs)
}

fn validate_codec_encode_io(session: &Session, meta: &CodecMeta) -> Result<(), String> {
    let inputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .encode_input_names
        .iter()
        .map(|name| {
            let kind = if name == "waveform" {
                DtypeKind::Float32
            } else {
                DtypeKind::Int32
            };
            (name.clone(), kind)
        })
        .collect();
    let outputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .encode_output_names
        .iter()
        .map(|name| (name.clone(), DtypeKind::Int32))
        .collect();
    validate_io(session, "Codec 编码模型", &inputs, &outputs)
}

fn validate_codec_decode_io(session: &Session, meta: &CodecMeta) -> Result<(), String> {
    let inputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .decode_input_names
        .iter()
        .map(|name| (name.clone(), DtypeKind::Int32))
        .collect();
    let outputs: Vec<(String, DtypeKind)> = meta
        .onnx
        .decode_output_names
        .iter()
        .map(|name| {
            let kind = if name == "audio" {
                DtypeKind::Float32
            } else {
                DtypeKind::Int32
            };
            (name.clone(), kind)
        })
        .collect();
    validate_io(session, "Codec 解码模型", &inputs, &outputs)
}

// ── 张量提取辅助 ───────────────────────────────────────────────────────────

fn extract_i32_tensor(
    value: &DynValue,
    label: &str,
) -> Result<(Vec<i64>, Vec<i32>), String> {
    if let Ok((shape, data)) = value.try_extract_tensor::<i32>() {
        return Ok((shape.to_vec(), data.to_vec()));
    }
    if let Ok((shape, data)) = value.try_extract_tensor::<i64>() {
        return Ok((
            shape.to_vec(),
            data.iter().map(|&v| v as i32).collect(),
        ));
    }
    if let Ok((shape, data)) = value.try_extract_tensor::<bool>() {
        return Ok((
            shape.to_vec(),
            data.iter().map(|&v| if v { 1 } else { 0 }).collect(),
        ));
    }
    if let Ok((shape, data)) = value.try_extract_tensor::<u8>() {
        return Ok((shape.to_vec(), data.iter().map(|&v| v as i32).collect()));
    }
    Err(format!("读取{label}失败：不支持的张量类型。"))
}

fn extract_last_hidden(
    value: &DynValue,
    hidden_size: usize,
    label: &str,
) -> Result<Vec<f32>, String> {
    let (shape, data) = value
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("读取{label}的 global_hidden 失败：{e}"))?;
    let shape: Vec<i64> = shape.to_vec();
    let hidden = hidden_size as i64;
    if shape.len() == 3 && shape[0] == 1 && shape[2] == hidden && shape[1] > 0 {
        let seq = shape[1] as usize;
        let h = hidden_size;
        let start = (seq - 1) * h;
        if data.len() < seq * h {
            return Err(format!("{label}的 global_hidden 数据长度不足。"));
        }
        Ok(data[start..start + h].to_vec())
    } else if shape.len() == 2 && shape[0] == 1 && shape[1] == hidden {
        Ok(data.to_vec())
    } else {
        Err(format!(
            "{label}的 global_hidden 形状不匹配：期望 [1, seq, {hidden_size}] 或 [1, {hidden_size}]，实际 {shape:?}。"
        ))
    }
}

// ── 提示行构造 ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct PromptRows {
    rows: Vec<Vec<i32>>,
    mask: Vec<i32>,
    width: usize,
}

fn text_rows(token_ids: &[i32], cfg: &TtsModelConfig) -> Vec<Vec<i32>> {
    token_ids
        .iter()
        .map(|&token| {
            let mut row = vec![cfg.audio_pad_token_id; cfg.row_width];
            row[0] = token;
            row
        })
        .collect()
}

fn audio_prefix_rows(
    prompt_audio_codes: &[Vec<i32>],
    cfg: &TtsModelConfig,
) -> Result<Vec<Vec<i32>>, String> {
    let mut rows = Vec::with_capacity(prompt_audio_codes.len());
    for (index, codes) in prompt_audio_codes.iter().enumerate() {
        if codes.len() != cfg.n_vq {
            return Err(format!(
                "提示音频第 {} 帧有 {} 个音频 token，期望 n_vq = {}。",
                index + 1,
                codes.len(),
                cfg.n_vq
            ));
        }
        let mut row = vec![cfg.audio_pad_token_id; cfg.row_width];
        row[0] = cfg.audio_user_slot_token_id;
        for (channel, &token) in codes.iter().enumerate() {
            row[channel + 1] = token;
        }
        rows.push(row);
    }
    Ok(rows)
}

/// 按官方语音克隆模板拼 prefill 输入行：前缀文本 → 参考音频帧 → 后缀文本。
fn build_voice_clone_rows(
    cfg: &TtsModelConfig,
    templates: &PromptTemplates,
    prompt_audio_codes: &[Vec<i32>],
    text_token_ids: &[i32],
) -> Result<PromptRows, String> {
    let mut prefix_ids = templates.user_prompt_prefix_token_ids.clone();
    prefix_ids.push(cfg.audio_start_token_id);
    let mut suffix_ids = Vec::new();
    suffix_ids.push(cfg.audio_end_token_id);
    suffix_ids.extend_from_slice(&templates.user_prompt_after_reference_token_ids);
    suffix_ids.extend_from_slice(text_token_ids);
    suffix_ids.extend_from_slice(&templates.assistant_prompt_prefix_token_ids);
    suffix_ids.push(cfg.audio_start_token_id);

    let mut rows = Vec::new();
    rows.extend(text_rows(&prefix_ids, cfg));
    rows.extend(audio_prefix_rows(prompt_audio_codes, cfg)?);
    rows.extend(text_rows(&suffix_ids, cfg));
    if rows.is_empty() {
        return Err("提示行为空，无法合成。".into());
    }
    let mask = vec![1; rows.len()];
    Ok(PromptRows {
        rows,
        mask,
        width: cfg.row_width,
    })
}

// ── 文本分块（对齐官方 split_voice_clone_text） ─────────────────────────────

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(ch as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
    })
}

fn is_sentence_end(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | '；' | ';')
}

fn is_clause_split(ch: char) -> bool {
    matches!(ch, ',' | '，' | '、' | '；' | ';' | '：' | ':')
}

fn is_closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\'' | '”' | '’' | ')' | ']' | '}' | '）' | '】' | '》' | '」' | '』'
    )
}

fn prepare_text_for_sentence_chunking(text: &str) -> Result<String, String> {
    let mut normalized = text.trim().to_string();
    if normalized.is_empty() {
        return Err("要合成的文本是空的。".into());
    }
    normalized = normalized.replace(['\r', '\n'], " ");
    while normalized.contains("  ") {
        normalized = normalized.replace("  ", " ");
    }
    if contains_cjk(&normalized) {
        let last = normalized.chars().last().unwrap_or('\0');
        if !is_sentence_end(last) {
            normalized.push('。');
        }
        return Ok(normalized);
    }
    if let Some(first) = normalized.chars().next() {
        if first.is_lowercase() {
            let mut upper: String = first.to_uppercase().collect();
            upper.push_str(&normalized[first.len_utf8()..]);
            normalized = upper;
        }
    }
    let last = normalized.chars().last().unwrap_or('\0');
    if last.is_alphanumeric() {
        normalized.push('.');
    }
    let word_count = normalized.split_whitespace().count();
    if word_count < 5 {
        normalized = format!("        {normalized}");
    }
    Ok(normalized)
}

fn split_text_by_punctuation(text: &str, predicate: fn(char) -> bool) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut current = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        current.push(ch);
        if predicate(ch) {
            let mut lookahead = index + 1;
            while lookahead < chars.len() && is_closing_punctuation(chars[lookahead]) {
                current.push(chars[lookahead]);
                lookahead += 1;
            }
            let sentence = current.trim();
            if !sentence.is_empty() {
                sentences.push(sentence.to_string());
            }
            current.clear();
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            index = lookahead;
            continue;
        }
        index += 1;
    }
    let tail = current.trim();
    if !tail.is_empty() {
        sentences.push(tail.to_string());
    }
    sentences
}

fn join_sentence_parts(left: &str, right: &str) -> String {
    if left.is_empty() {
        return right.to_string();
    }
    if right.is_empty() {
        return left.to_string();
    }
    if contains_cjk(left) || contains_cjk(right) {
        return format!("{left}{right}");
    }
    format!("{left} {right}")
}

fn count_tokens(tokenizer: &Tokenizer, text: &str) -> Result<usize, String> {
    tokenizer
        .encode(text)
        .map(|ids| ids.len())
        .map_err(|e| format!("分词阶段失败：{e}"))
}

fn split_text_by_token_budget(
    tokenizer: &Tokenizer,
    text: &str,
    max_tokens: usize,
) -> Result<Vec<String>, String> {
    let mut remaining = text.trim().to_string();
    if remaining.is_empty() {
        return Ok(Vec::new());
    }
    let mut pieces = Vec::new();
    while !remaining.is_empty() {
        if count_tokens(tokenizer, &remaining)? <= max_tokens {
            pieces.push(remaining);
            break;
        }
        let chars: Vec<char> = remaining.chars().collect();
        let mut low = 1usize;
        let mut high = chars.len();
        let mut best = 1usize;
        while low <= high {
            let middle = (low + high) / 2;
            let candidate: String = chars[..middle].iter().collect();
            let candidate = candidate.trim();
            if candidate.is_empty() {
                low = middle + 1;
                continue;
            }
            if count_tokens(tokenizer, candidate)? <= max_tokens {
                best = middle;
                low = middle + 1;
            } else {
                high = middle - 1;
            }
        }
        let prefix = &chars[..best];
        let mut preferred_index: Option<usize> = None;
        let scan_min = (prefix.len() as i64 - 25).max(-1);
        let mut scan = prefix.len() as i64 - 1;
        while scan > scan_min {
            let ch = prefix[scan as usize];
            if is_clause_split(ch) || is_sentence_end(ch) || ch == ' ' {
                preferred_index = Some(scan as usize + 1);
                break;
            }
            scan -= 1;
        }
        let mut cut_index = preferred_index.unwrap_or(best);
        if cut_index == 0 {
            cut_index = best;
        }
        let mut piece: String = chars[..cut_index].iter().collect();
        piece = piece.trim().to_string();
        if piece.is_empty() {
            piece = chars[..best].iter().collect::<String>();
            piece = piece.trim().to_string();
            cut_index = best;
        }
        pieces.push(piece);
        remaining = chars[cut_index..]
            .iter()
            .collect::<String>()
            .trim()
            .to_string();
    }
    Ok(pieces)
}

fn split_voice_clone_text(
    tokenizer: &Tokenizer,
    text: &str,
    max_tokens: usize,
) -> Result<Vec<String>, String> {
    let normalized_text = text.trim();
    if normalized_text.is_empty() {
        return Ok(Vec::new());
    }
    let safe_max = max_tokens.max(1);
    let prepared = prepare_text_for_sentence_chunking(normalized_text)?;
    let mut sentence_candidates = split_text_by_punctuation(&prepared, is_sentence_end);
    if sentence_candidates.is_empty() {
        sentence_candidates = vec![prepared.trim().to_string()];
    }
    let mut slices: Vec<(usize, String)> = Vec::new();
    for sentence in sentence_candidates {
        let sentence = sentence.trim();
        if sentence.is_empty() {
            continue;
        }
        let count = count_tokens(tokenizer, sentence)?;
        if count <= safe_max {
            slices.push((count, sentence.to_string()));
            continue;
        }
        let mut clauses = split_text_by_punctuation(sentence, is_clause_split);
        if clauses.len() <= 1 {
            clauses = vec![sentence.to_string()];
        }
        for clause in clauses {
            let clause = clause.trim();
            if clause.is_empty() {
                continue;
            }
            let clause_count = count_tokens(tokenizer, clause)?;
            if clause_count <= safe_max {
                slices.push((clause_count, clause.to_string()));
                continue;
            }
            for piece in split_text_by_token_budget(tokenizer, clause, safe_max)? {
                let piece = piece.trim();
                if !piece.is_empty() {
                    let piece_count = count_tokens(tokenizer, piece)?;
                    slices.push((piece_count, piece.to_string()));
                }
            }
        }
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_count = 0usize;
    for (count, sentence) in slices {
        if current.is_empty() {
            current = sentence;
            current_count = count;
            continue;
        }
        if current_count + count > safe_max {
            chunks.push(current.trim().to_string());
            current = sentence;
            current_count = count;
        } else {
            current = join_sentence_parts(&current, &sentence);
            current_count = count_tokens(tokenizer, &current)?;
        }
    }
    if !current.is_empty() {
        chunks.push(current.trim().to_string());
    }
    Ok(if chunks.len() > 1 {
        chunks
    } else {
        vec![normalized_text.to_string()]
    })
}

fn inter_chunk_pause_seconds(text_chunk: &str) -> f64 {
    let word_count = text_chunk.split_whitespace().count();
    if word_count <= 4 {
        PAUSE_SHORT_SECONDS
    } else {
        PAUSE_LONG_SECONDS
    }
}

// ── 确定性 PRNG ────────────────────────────────────────────────────────────

struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        // SplitMix64：状态推进与输出混合，确定性且分布足够均匀。
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// [0, 1) 的 24-bit 均匀浮点。
    fn next_f32(&mut self) -> f32 {
        let v = (self.next_u64() >> 40) as u32;
        v as f32 / 16_777_216.0f32
    }
}

fn clamp_random_u(value: f32) -> f32 {
    value.clamp(0.0, 0.999_999_94)
}

// ── 参考音频与 WAV 解析 ─────────────────────────────────────────────────────

#[derive(Debug)]
struct RefWaveform {
    channels: usize,
    samples: usize,
    /// 声道优先：[ch0 samples..., ch1 samples...]。
    data: Vec<f32>,
}

fn read_reference_wav(path: &Path) -> Result<RefWaveform, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取失败（{}）：{e}", path.display()))?;
    parse_reference_wav(&bytes)
}

/// 只检查参考音频格式（不解码给引擎）；界面导入克隆音色时用，和合成时走同一套规则。
pub fn validate_reference_wav_bytes(bytes: &[u8]) -> Result<(), String> {
    parse_reference_wav(bytes).map(|_| ())
}

fn parse_reference_wav(bytes: &[u8]) -> Result<RefWaveform, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("不是合法的 RIFF/WAVE 文件。".into());
    }
    let mut offset = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16, u16)> = None;
    let mut data: Option<&[u8]> = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let body_start = offset + 8;
        let body_end = body_start
            .checked_add(size)
            .ok_or_else(|| "WAV 块长度溢出。".to_string())?;
        if body_end > bytes.len() {
            return Err("WAV 文件被截断（块长度超过文件大小）。".into());
        }
        let body = &bytes[body_start..body_end];
        if id == b"fmt " {
            if body.len() < 16 {
                return Err("WAV 的 fmt 块太短。".into());
            }
            let audio_format = u16::from_le_bytes([body[0], body[1]]);
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let block_align = u16::from_le_bytes([body[12], body[13]]);
            let bits = u16::from_le_bytes([body[14], body[15]]);
            fmt = Some((audio_format, channels, sample_rate, block_align, bits));
        } else if id == b"data" && data.is_none() {
            data = Some(body);
        }
        offset = body_end + (size & 1);
    }
    let (audio_format, channels, sample_rate, block_align, bits) =
        fmt.ok_or_else(|| "WAV 缺少 fmt 块。".to_string())?;
    if audio_format != 1 {
        return Err(format!(
            "只支持未压缩 PCM WAV，实际格式码是 {audio_format}。"
        ));
    }
    if sample_rate != MOSS_SAMPLE_RATE {
        return Err(format!(
            "采样率是 {sample_rate} Hz，只支持 {MOSS_SAMPLE_RATE} Hz（48 kHz）。"
        ));
    }
    if channels != 2 {
        return Err(format!("声道数是 {channels}，只支持 2 声道（立体声）。"));
    }
    let channels = channels as usize;
    if bits != 16 {
        return Err(format!("位深是 {bits}，只支持 16-bit PCM。"));
    }
    if block_align != 4 {
        return Err(format!(
            "块对齐是 {block_align} 字节，2 声道 16-bit PCM 应为 4 字节。"
        ));
    }
    let data = data.ok_or_else(|| "WAV 缺少 data 块。".to_string())?;
    if data.is_empty() {
        return Err("data 块是空的。".into());
    }
    if data.len() % 4 != 0 {
        return Err("data 块长度不是 4 字节的整数倍（2 声道 16-bit PCM）。".into());
    }
    let samples = data.len() / 4;
    let mut flat = vec![0.0f32; channels * samples];
    for i in 0..samples {
        for ch in 0..channels {
            let idx = (i * channels + ch) * 2;
            let v = i16::from_le_bytes([data[idx], data[idx + 1]]);
            flat[ch * samples + i] = v as f32 / 32768.0;
        }
    }
    Ok(RefWaveform {
        channels,
        samples,
        data: flat,
    })
}

// ── 参考音频编码与整段解码 ──────────────────────────────────────────────────

fn encode_reference_codes(
    session: &mut Session,
    wave: &RefWaveform,
    n_vq: usize,
) -> Result<Vec<Vec<i32>>, String> {
    if wave.channels != 2 || wave.samples == 0 {
        return Err("参考音频声道数或采样点数不合法。".into());
    }
    if wave.samples > i32::MAX as usize {
        return Err("参考音频太长。".into());
    }
    let waveform = Tensor::<f32>::from_array((
        vec![1i64, wave.channels as i64, wave.samples as i64],
        wave.data.clone(),
    ))
    .map_err(|e| format!("构造参考音频 waveform 张量失败：{e}"))?;
    let lengths = Tensor::<i32>::from_array((vec![1i64], vec![wave.samples as i32]))
        .map_err(|e| format!("构造参考音频 input_lengths 张量失败：{e}"))?;
    let feeds: Vec<(&str, SessionInputValue<'_>)> = vec![
        ("waveform", waveform.into()),
        ("input_lengths", lengths.into()),
    ];
    let mut outputs = session
        .run(feeds)
        .map_err(|e| format!("参考音频编码失败：{e}"))?;
    let codes_val = outputs
        .remove("audio_codes")
        .ok_or_else(|| "Codec 编码模型缺少输出「audio_codes」。".to_string())?;
    let lens_val = outputs
        .remove("audio_code_lengths")
        .ok_or_else(|| "Codec 编码模型缺少输出「audio_code_lengths」。".to_string())?;
    let (shape, codes) = extract_i32_tensor(&codes_val, "参考音频的 audio_codes")?;
    let (_, lens) = extract_i32_tensor(&lens_val, "参考音频的 audio_code_lengths")?;
    drop(outputs);
    if shape.len() != 3 || shape[0] != 1 {
        return Err(format!(
            "参考音频编码输出的 audio_codes 形状不支持：{shape:?}。"
        ));
    }
    let frames_available = shape[1] as usize;
    let quantizers = shape[2] as usize;
    if quantizers != n_vq {
        return Err(format!(
            "参考音频编码输出有 {quantizers} 个量化通道，期望 n_vq = {n_vq}。"
        ));
    }
    let code_length = lens.first().copied().unwrap_or(0);
    if code_length < 0 || code_length as usize > frames_available {
        return Err(format!(
            "参考音频编码返回的帧数 {code_length} 超出输出范围 0..{frames_available}。"
        ));
    }
    let mut rows = Vec::with_capacity(code_length as usize);
    for frame in 0..code_length as usize {
        let start = frame * quantizers;
        rows.push(codes[start..start + quantizers].to_vec());
    }
    if rows.is_empty() {
        return Err("参考音频编码没有产生任何音频帧。".into());
    }
    Ok(rows)
}

fn decode_frames(loaded: &mut Loaded, frames: &[Vec<i32>]) -> Result<Vec<f32>, String> {
    if frames.is_empty() {
        return Err("解码阶段没有收到音频帧。".into());
    }
    let channels = loaded.codec_meta.codec_config.channels;
    let n_vq = loaded.codec_meta.codec_config.num_quantizers;
    if channels != 2 {
        return Err(format!(
            "Codec 输出声道数 {channels} 不是 2，当前引擎只支持立体声。"
        ));
    }
    let mut flat = Vec::with_capacity(frames.len() * n_vq);
    for (index, row) in frames.iter().enumerate() {
        if row.len() != n_vq {
            return Err(format!(
                "解码阶段第 {} 帧有 {} 个音频 token，期望 {n_vq}。",
                index + 1,
                row.len()
            ));
        }
        flat.extend_from_slice(row);
    }
    let codes = Tensor::<i32>::from_array((
        vec![1i64, frames.len() as i64, n_vq as i64],
        flat,
    ))
    .map_err(|e| format!("构造 codec 输入 audio_codes 失败：{e}"))?;
    let lengths = Tensor::<i32>::from_array((vec![1i64], vec![frames.len() as i32]))
        .map_err(|e| format!("构造 codec 输入 audio_code_lengths 失败：{e}"))?;
    let feeds: Vec<(&str, SessionInputValue<'_>)> = vec![
        ("audio_codes", codes.into()),
        ("audio_code_lengths", lengths.into()),
    ];
    let mut outputs = loaded
        .codec_decode
        .run(feeds)
        .map_err(|e| format!("Codec 解码失败：{e}"))?;
    let audio_val = outputs
        .remove("audio")
        .ok_or_else(|| "Codec 解码模型缺少输出「audio」。".to_string())?;
    let len_val = outputs
        .remove("audio_lengths")
        .ok_or_else(|| "Codec 解码模型缺少输出「audio_lengths」。".to_string())?;
    let (shape, data) = audio_val
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("读取 Codec 输出 audio 失败：{e}"))?;
    let shape: Vec<i64> = shape.to_vec();
    let (_, lens) = extract_i32_tensor(&len_val, "Codec 输出的 audio_lengths")?;
    drop(outputs);
    if shape.len() != 3 || shape[0] != 1 || shape[1] != channels as i64 {
        return Err(format!(
            "Codec 输出 audio 形状不支持：期望 [1, {channels}, samples]，实际 {shape:?}。"
        ));
    }
    let total_samples = shape[2].max(0) as usize;
    if data.len() < channels * total_samples {
        return Err("Codec 输出 audio 数据长度不足。".into());
    }
    let audio_length = lens.first().copied().unwrap_or(0);
    if audio_length <= 0 || audio_length as usize > total_samples {
        return Err(format!(
            "Codec 返回的音频长度 {audio_length} 不在 1..={total_samples} 内。"
        ));
    }
    let len = audio_length as usize;
    let mut interleaved = Vec::with_capacity(len * channels);
    for sample in 0..len {
        for ch in 0..channels {
            interleaved.push(data[ch * total_samples + sample]);
        }
    }
    Ok(interleaved)
}

// ── 单块生成 ───────────────────────────────────────────────────────────────

fn generate_chunk_frames(
    loaded: &mut Loaded,
    prompt_audio_codes: &[Vec<i32>],
    text_token_ids: &[i32],
    rng: &mut Rng,
) -> Result<Vec<Vec<i32>>, String> {
    let cfg = loaded.meta.model_config.clone();
    let templates = loaded.manifest.prompt_templates.clone();
    let defaults = loaded.manifest.generation_defaults.clone();
    let prefill_output_names = loaded.meta.onnx.prefill_output_names.clone();
    let decode_input_names = loaded.meta.onnx.decode_input_names.clone();
    let decode_output_names = loaded.meta.onnx.decode_output_names.clone();

    let rows = build_voice_clone_rows(&cfg, &templates, prompt_audio_codes, text_token_ids)?;
    let rows_len = rows.rows.len();
    let hidden_size = cfg.hidden_size;
    let n_vq = cfg.n_vq;
    let row_width = cfg.row_width;
    let codebook = cfg.audio_codebook_sizes[0];
    if rows.width != row_width {
        return Err("提示行宽度和 ttsMeta.model_config.row_width 不一致。".into());
    }
    let flat: Vec<i32> = rows.rows.iter().flat_map(|row| row.iter().copied()).collect();
    let input_ids = Tensor::<i32>::from_array((
        vec![1i64, rows_len as i64, row_width as i64],
        flat,
    ))
    .map_err(|e| format!("构造 prefill 输入 input_ids 失败：{e}"))?;
    let attention_mask = Tensor::<i32>::from_array((
        vec![1i64, rows_len as i64],
        rows.mask.clone(),
    ))
    .map_err(|e| format!("构造 prefill 输入 attention_mask 失败：{e}"))?;
    let feeds: Vec<(&str, SessionInputValue<'_>)> = vec![
        ("input_ids", input_ids.into()),
        ("attention_mask", attention_mask.into()),
    ];
    let mut outputs = loaded
        .prefill
        .run(feeds)
        .map_err(|e| format!("Prefill 模型推理失败：{e}"))?;
    let global_val = outputs
        .remove("global_hidden")
        .ok_or_else(|| "Prefill 模型缺少输出「global_hidden」。".to_string())?;
    let mut global_hidden = extract_last_hidden(&global_val, hidden_size, "Prefill 模型")?;
    let mut past: HashMap<String, DynValue> = HashMap::new();
    for present in &prefill_output_names[1..] {
        let past_name = present.replacen("present_", "past_", 1);
        let val = outputs
            .remove(present)
            .ok_or_else(|| format!("Prefill 模型缺少输出「{present}」。"))?;
        past.insert(past_name, val);
    }
    drop(outputs);

    let mut past_valid_length = rows_len as i32;
    let mut seen_mask = vec![0i32; n_vq * codebook];
    let mut generated: Vec<Vec<i32>> = Vec::new();
    let max_new_frames = defaults.max_new_frames;

    for _step in 0..max_new_frames {
        let assistant_u = clamp_random_u(rng.next_f32());
        let audio_u: Vec<f32> = (0..n_vq)
            .map(|_| clamp_random_u(rng.next_f32()))
            .collect();
        let hidden_t = Tensor::<f32>::from_array((
            vec![1i64, hidden_size as i64],
            global_hidden.clone(),
        ))
        .map_err(|e| format!("构造固定采样输入 global_hidden 失败：{e}"))?;
        let mask_t = Tensor::<i32>::from_array((
            vec![1i64, n_vq as i64, codebook as i64],
            seen_mask.clone(),
        ))
        .map_err(|e| format!("构造固定采样输入 repetition_seen_mask 失败：{e}"))?;
        let assistant_t = Tensor::<f32>::from_array((vec![1i64], vec![assistant_u]))
            .map_err(|e| format!("构造固定采样输入 assistant_random_u 失败：{e}"))?;
        let audio_t = Tensor::<f32>::from_array((vec![1i64, n_vq as i64], audio_u))
            .map_err(|e| format!("构造固定采样输入 audio_random_u 失败：{e}"))?;
        let feeds: Vec<(&str, SessionInputValue<'_>)> = vec![
            ("global_hidden", hidden_t.into()),
            ("repetition_seen_mask", mask_t.into()),
            ("assistant_random_u", assistant_t.into()),
            ("audio_random_u", audio_t.into()),
        ];
        let mut outputs = loaded
            .local_fixed
            .run(feeds)
            .map_err(|e| format!("固定采样模型推理失败：{e}"))?;
        let continue_val = outputs
            .remove("should_continue")
            .ok_or_else(|| "固定采样模型缺少输出「should_continue」。".to_string())?;
        let frame_val = outputs
            .remove("frame_token_ids")
            .ok_or_else(|| "固定采样模型缺少输出「frame_token_ids」。".to_string())?;
        let (_, continue_data) =
            extract_i32_tensor(&continue_val, "固定采样模型的 should_continue")?;
        let (_, frame_data) =
            extract_i32_tensor(&frame_val, "固定采样模型的 frame_token_ids")?;
        drop(outputs);
        let should_continue = continue_data.first().copied().unwrap_or(0) != 0;
        if !should_continue {
            break;
        }
        if frame_data.len() != n_vq {
            return Err(format!(
                "固定采样模型返回了 {} 个音频 token，期望 {n_vq} 个。",
                frame_data.len()
            ));
        }
        for (channel, &token) in frame_data.iter().enumerate() {
            if token < 0 || token as usize >= codebook {
                return Err(format!(
                    "固定采样模型返回了超出码本范围的音频 token {token}（声道 {}，码本大小 {codebook}）。",
                    channel + 1
                ));
            }
            seen_mask[channel * codebook + token as usize] = 1;
        }
        generated.push(frame_data.clone());
        if generated.len() >= max_new_frames {
            break;
        }

        let mut row = vec![cfg.audio_pad_token_id; row_width];
        row[0] = cfg.audio_assistant_slot_token_id;
        for (channel, &token) in frame_data.iter().enumerate() {
            row[channel + 1] = token;
        }
        let row_t = Tensor::<i32>::from_array((vec![1i64, 1i64, row_width as i64], row))
            .map_err(|e| format!("构造 decode_step 输入 input_ids 失败：{e}"))?;
        let len_t = Tensor::<i32>::from_array((vec![1i64], vec![past_valid_length]))
            .map_err(|e| format!("构造 decode_step 输入 past_valid_lengths 失败：{e}"))?;
        let mut dfeeds: Vec<(&str, SessionInputValue<'_>)> =
            Vec::with_capacity(decode_input_names.len());
        dfeeds.push(("input_ids", row_t.into()));
        dfeeds.push(("past_valid_lengths", len_t.into()));
        for input_name in &decode_input_names[2..] {
            let value = past
                .remove(input_name)
                .ok_or_else(|| format!("Decode 模型缺少输入缓存「{input_name}」。"))?;
            dfeeds.push((input_name.as_str(), value.into()));
        }
        let mut dout = loaded
            .decode_step
            .run(dfeeds)
            .map_err(|e| format!("Decode 模型推理失败：{e}"))?;
        let dh_val = dout
            .remove("global_hidden")
            .ok_or_else(|| "Decode 模型缺少输出「global_hidden」。".to_string())?;
        global_hidden = extract_last_hidden(&dh_val, hidden_size, "Decode 模型")?;
        let mut next_past: HashMap<String, DynValue> = HashMap::new();
        for present in &decode_output_names[1..] {
            let past_name = present.replacen("present_", "past_", 1);
            let value = dout
                .remove(present)
                .ok_or_else(|| format!("Decode 模型缺少输出「{present}」。"))?;
            next_past.insert(past_name, value);
        }
        drop(dout);
        past = next_past;
        past_valid_length += 1;
    }

    if generated.is_empty() {
        return Err("生成阶段没有产生任何音频帧（模型第一帧就返回了停止）。".into());
    }
    Ok(generated)
}

// ── 音色提示码与整段合成 ────────────────────────────────────────────────────

fn prompt_codes_for_voice(
    loaded: &mut Loaded,
    voice: &TtsVoice,
    root: &Path,
) -> Result<Vec<Vec<i32>>, String> {
    if let Some(rel) = &voice.reference_audio {
        let path = root.join(rel);
        // 缓存键带上文件大小和修改时间：克隆音色删掉再新加会复用 clone-N 这个 id，
        // 不能把旧参考音频的编码结果套到新文件上。
        let cache_key = match std::fs::metadata(&path) {
            Ok(meta) => {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{}|{}|{}|{}", voice.id, rel, meta.len(), modified)
            }
            Err(_) => voice.id.clone(),
        };
        if let Some(cached) = loaded.reference_codes.get(&cache_key) {
            return Ok(cached.clone());
        }
        if !path.is_file() {
            return Err(format!(
                "音色「{}」的参考音频不存在：{}",
                voice.label,
                path.display()
            ));
        }
        let wave = read_reference_wav(&path)
            .map_err(|e| format!("音色「{}」的参考音频「{}」{e}", voice.label, rel))?;
        let n_vq = loaded.meta.model_config.n_vq;
        let codes = encode_reference_codes(&mut loaded.codec_encode, &wave, n_vq)
            .map_err(|e| format!("音色「{}」的参考音频编码失败：{e}", voice.label))?;
        let codebook = loaded.meta.model_config.audio_codebook_sizes[0];
        for (frame_index, row) in codes.iter().enumerate() {
            for (channel, &token) in row.iter().enumerate() {
                if token < 0 || token as usize >= codebook {
                    return Err(format!(
                        "音色「{}」的参考音频编码结果第 {} 帧第 {} 通道的 token {token} 超出码本范围 0..{codebook}。",
                        voice.label,
                        frame_index + 1,
                        channel + 1
                    ));
                }
            }
        }
        loaded.reference_codes.insert(cache_key, codes.clone());
        return Ok(codes);
    }
    let builtin = loaded
        .manifest
        .builtin_voice(&voice.id)
        .ok_or_else(|| {
            format!(
                "音色「{}」既不在 promptManifest.builtin_voices 里，也没有参考音频。",
                voice.id
            )
        })?;
    Ok(builtin.prompt_audio_codes.clone())
}

fn synthesize_text(
    loaded: &mut Loaded,
    voice: &TtsVoice,
    root: &Path,
    text: &str,
) -> Result<SynthAudio, String> {
    let prompt_codes = prompt_codes_for_voice(loaded, voice, root)?;
    let chunks = split_voice_clone_text(&loaded.tokenizer, text, MOSS_MAX_TEXT_TOKENS)?;
    if chunks.is_empty() {
        return Err("文本切块后没有可合成的内容。".into());
    }
    let sample_rate = loaded.codec_meta.codec_config.sample_rate;
    let channels = loaded.codec_meta.codec_config.channels;
    let mut rng = Rng::new(DEFAULT_RNG_SEED);
    let mut pcm: Vec<f32> = Vec::new();
    for (chunk_index, chunk) in chunks.iter().enumerate() {
        let text_ids = loaded
            .tokenizer
            .encode(chunk)
            .map_err(|e| format!("分词阶段失败：{e}"))?;
        if text_ids.is_empty() {
            return Err("分词阶段没有得到任何 token。".into());
        }
        let frames = generate_chunk_frames(loaded, &prompt_codes, &text_ids, &mut rng)
            .map_err(|e| format!("第 {} 块：{e}", chunk_index + 1))?;
        let decoded = decode_frames(loaded, &frames)
            .map_err(|e| format!("第 {} 块：{e}", chunk_index + 1))?;
        if decoded.is_empty() {
            return Err(format!("第 {} 块解码后没有音频采样。", chunk_index + 1));
        }
        pcm.extend_from_slice(&decoded);
        if chunk_index + 1 < chunks.len() {
            let pause_seconds = inter_chunk_pause_seconds(chunk);
            let pause_samples = (sample_rate as f64 * pause_seconds).round().max(0.0) as usize;
            pcm.extend(std::iter::repeat(0.0f32).take(pause_samples * channels));
        }
    }
    let bytes = audio::wav_channels(&pcm, channels as u16, sample_rate);
    Ok(SynthAudio {
        bytes,
        mime: SpeechFormat::Wav.mime().to_string(),
        format: SpeechFormat::Wav,
        sample_rate,
        warnings: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::extension::manifest::MatchaTts;
    use serde_json::json;

    fn bundled_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tts-pack/kivai_tts_moss_nano")
    }

    fn bundled_tokenizer() -> Option<Tokenizer> {
        let path = bundled_root().join("models/tokenizer.model");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            // 源码仓库不带 tts-pack；解压 Release 附件后这些测试仍会完整跑。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("读取 {} 失败：{e}", path.display()),
        };
        Some(Tokenizer::from_bytes(&bytes).expect("解析官方 tokenizer.model"))
    }

    fn sample_cfg() -> TtsModelConfig {
        TtsModelConfig {
            n_vq: 16,
            row_width: 17,
            hidden_size: 8,
            global_layers: 2,
            vocab_size: 16384,
            audio_codebook_sizes: vec![1024; 16],
            audio_pad_token_id: 1024,
            pad_token_id: 3,
            im_start_token_id: 4,
            im_end_token_id: 5,
            audio_start_token_id: 6,
            audio_end_token_id: 7,
            audio_user_slot_token_id: 8,
            audio_assistant_slot_token_id: 9,
        }
    }

    fn sample_templates() -> PromptTemplates {
        PromptTemplates {
            user_prompt_prefix_token_ids: vec![600, 289],
            user_prompt_after_reference_token_ids: vec![3965, 7738],
            assistant_prompt_prefix_token_ids: vec![10356, 14, 5, 4, 8165, 430],
        }
    }

    #[test]
    fn prompt_rows_match_official_layout() {
        let cfg = sample_cfg();
        let templates = sample_templates();
        let codes = vec![vec![10; 16], vec![11; 16]];
        let rows = build_voice_clone_rows(&cfg, &templates, &codes, &[100, 101])
            .expect("build rows");
        let prefix_len = templates.user_prompt_prefix_token_ids.len() + 1;
        assert_eq!(rows.width, 17);
        assert_eq!(rows.rows.len(), prefix_len + 2 + 1 + templates.user_prompt_after_reference_token_ids.len() + 2 + templates.assistant_prompt_prefix_token_ids.len() + 1);
        assert_eq!(rows.mask, vec![1; rows.rows.len()]);
        // 前缀最后一行为 audio_start 文本行。
        let prefix_last = &rows.rows[prefix_len - 1];
        assert_eq!(prefix_last[0], cfg.audio_start_token_id);
        assert!(prefix_last[1..].iter().all(|&v| v == cfg.audio_pad_token_id));
        // 参考音频帧：首列 audio_user_slot，后面 16 个 code。
        let audio_row = &rows.rows[prefix_len];
        assert_eq!(audio_row[0], cfg.audio_user_slot_token_id);
        assert_eq!(&audio_row[1..], &[10i32; 16]);
        // 后缀第一行为 audio_end。
        let suffix_first = &rows.rows[prefix_len + 2];
        assert_eq!(suffix_first[0], cfg.audio_end_token_id);
        // 文本 token 行排在 after_reference 之后。
        let text_row = &rows.rows[prefix_len + 2 + 1 + templates.user_prompt_after_reference_token_ids.len()];
        assert_eq!(text_row[0], 100);
        assert_eq!(text_row[1..], vec![cfg.audio_pad_token_id; 16]);
        // 最后一行是 audio_start。
        assert_eq!(rows.rows.last().unwrap()[0], cfg.audio_start_token_id);
        // 每一行宽度都是 17。
        assert!(rows.rows.iter().all(|row| row.len() == 17));
    }

    #[test]
    fn audio_prefix_rows_reject_wrong_width() {
        let cfg = sample_cfg();
        let err = audio_prefix_rows(&[vec![1; 15]], &cfg).unwrap_err();
        assert!(err.contains("n_vq"), "unexpected error: {err}");
    }

    #[test]
    fn chunks_respect_token_budget_and_punctuation() {
        let Some(tok) = bundled_tokenizer() else { return };
        let text = "你好，世界。这是第二句话！This is a relatively long English sentence that should be chunked into more than one piece because it exceeds the token budget for a single chunk when we keep adding words and clauses.";
        let chunks = split_voice_clone_text(&tok, text, 16).expect("split");
        assert!(chunks.len() > 1, "chunks = {chunks:?}");
        for chunk in &chunks {
            let ids = tok.encode(chunk).unwrap();
            assert!(ids.len() <= 16, "chunk {chunk:?} has {} tokens", ids.len());
        }
        // 中文默认补句号并保留；英文首字母大写规则只在预处理阶段，单块返回原文。
        let single = split_voice_clone_text(&tok, "你好", 75).unwrap();
        assert_eq!(single, vec!["你好".to_string()]);
    }

    #[test]
    fn english_short_text_prepends_spaces_for_single_chunk_only() {
        let Some(tok) = bundled_tokenizer() else { return };
        let single = split_voice_clone_text(&tok, "hello world", 75).unwrap();
        assert_eq!(single, vec!["hello world".to_string()]);
        // 预处理（补大写、补句点、短句前导空格）仍按官方规则工作。
        let prepared = prepare_text_for_sentence_chunking("hello world").unwrap();
        assert_eq!(prepared, "        Hello world.");
    }

    #[test]
    fn rng_is_reproducible_and_in_range() {
        let mut a = Rng::new(1234);
        let mut b = Rng::new(1234);
        let seq_a: Vec<f32> = (0..10).map(|_| a.next_f32()).collect();
        let seq_b: Vec<f32> = (0..10).map(|_| b.next_f32()).collect();
        assert_eq!(seq_a, seq_b);
        for v in (0..1000).map(|_| a.next_f32()) {
            assert!((0.0..1.0).contains(&v));
            assert!(clamp_random_u(v) <= 0.999_999_94);
        }
        assert_eq!(clamp_random_u(5.0), 0.999_999_94);
    }

    #[test]
    fn reference_wav_requires_48k_stereo_pcm16() {
        // 一个最小合法 48k 立体声 PCM16 WAV（2 个采样帧）。
        fn wav_bytes(sample_rate: u32, channels: u16, bits: u16) -> Vec<u8> {
            let data = [0u8, 0, 1, 0, 2, 0, 3, 0];
            let mut out = Vec::new();
            out.extend_from_slice(b"RIFF");
            out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
            out.extend_from_slice(b"WAVE");
            out.extend_from_slice(b"fmt ");
            out.extend_from_slice(&16u32.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&channels.to_le_bytes());
            out.extend_from_slice(&sample_rate.to_le_bytes());
            out.extend_from_slice(&(sample_rate * channels as u32 * (bits as u32 / 8)).to_le_bytes());
            out.extend_from_slice(&(channels * (bits / 8)).to_le_bytes());
            out.extend_from_slice(&bits.to_le_bytes());
            out.extend_from_slice(b"data");
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&data);
            out
        }
        let tmp = std::env::temp_dir().join(format!("kivai_moss_wav_test_{}.wav", std::process::id()));
        let write = |bytes: &[u8]| std::fs::write(&tmp, bytes).unwrap();
        write(&wav_bytes(48000, 2, 16));
        let parsed = read_reference_wav(&tmp).expect("valid wav");
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.samples, 2);
        // 交错：L0=0, R0=1, L1=2, R1=3，声道优先展开。
        assert_eq!(parsed.data, vec![0.0, 2.0 / 32768.0, 1.0 / 32768.0, 3.0 / 32768.0]);

        for (sr, ch, bits, needle) in [
            (44100u32, 2u16, 16u16, "48000"),
            (48000, 1, 16, "声道"),
            (48000, 2, 8, "16-bit"),
        ] {
            write(&wav_bytes(sr, ch, bits));
            let err = read_reference_wav(&tmp).unwrap_err();
            assert!(err.contains(needle), "unexpected error: {err}");
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn pause_threshold_matches_official_short_long_choice() {
        assert_eq!(inter_chunk_pause_seconds("你好"), 0.40);
        assert_eq!(inter_chunk_pause_seconds("one two three four"), 0.40);
        assert_eq!(inter_chunk_pause_seconds("one two three four five"), 0.24);
    }

    #[test]
    fn moss_tts_fixture_compiles_only_for_shape_check() {
        // 确保 Matcha 与 MOSS 的公共类型同时可用（manifest 测试覆盖真实解析）；
        // 这里只做一个编译期类型断言，不读取文件系统。
        let _ = std::mem::size_of::<MatchaTts>();
        let _: serde_json::Value = json!({ "sampleRate": MOSS_SAMPLE_RATE });
    }

    #[test]
    #[ignore]
    fn real_model_smoke_synthesizes_short_text() {
        let root = bundled_root();
        let models = root.join("models");
        let spec = MossTts {
            voices: vec![
                TtsVoice {
                    id: "Junhao".into(),
                    label: "CN 欢迎关注模思智能".into(),
                    default: true,
                    reference_audio: None,
                },
                TtsVoice {
                    id: "Ava".into(),
                    label: "EN The Bitter Lesson".into(),
                    default: false,
                    reference_audio: None,
                },
            ],
            tts_meta: "models/tts_browser_onnx_meta.json".into(),
            codec_meta: "models/codec_browser_onnx_meta.json".into(),
            prompt_manifest: "models/browser_poc_manifest.json".into(),
            tokenizer: "models/tokenizer.model".into(),
            variant: "int8".into(),
            prefill: "models/int8/moss_tts_prefill.onnx".into(),
            decode_step: "models/int8/moss_tts_decode_step.onnx".into(),
            local_fixed_sampled_frame: "models/int8/moss_tts_local_fixed_sampled_frame.onnx".into(),
            global_data: "models/int8/moss_tts_global_shared_int8.data".into(),
            local_data: "models/int8/moss_tts_local_fixed_sampled_frame_int8.data".into(),
            codec_encode: "models/moss_audio_tokenizer_encode.onnx".into(),
            codec_encode_data: "models/moss_audio_tokenizer_encode.data".into(),
            codec_decode: "models/moss_audio_tokenizer_decode_full.onnx".into(),
            codec_decode_data: "models/moss_audio_tokenizer_decode_shared.data".into(),
            sample_rate: 48000,
            voice_clone: false,
            sha256: Default::default(),
        };
        let _ = models;
        let engine = MossEngine::new(spec, root);
        let request = |text: &str, voice: &str| SynthRequest {
            text: text.into(),
            voice: voice.into(),
            speed: None,
            format: SpeechFormat::Wav,
        };
        let audio = engine
            .synthesize(&request("你好，欢迎使用本地配音。", "Junhao"))
            .expect("real MOSS synthesis zh");
        assert_eq!(audio.format, SpeechFormat::Wav);
        assert_eq!(audio.sample_rate, 48000);
        assert!(audio.bytes.len() > 44);
        assert_eq!(&audio.bytes[0..4], b"RIFF");
        // 立体声 16-bit
        assert_eq!(&audio.bytes[22..24], &2u16.to_le_bytes());
        assert_eq!(&audio.bytes[34..36], &16u16.to_le_bytes());
        let sample_count = (audio.bytes.len() - 44) / 4;
        assert!(sample_count > 4800, "expected at least 0.1s audio, got {sample_count} samples");
        let mut sum_sq = 0.0f64;
        let mut peak = 0.0f32;
        for chunk in audio.bytes[44..].chunks_exact(2) {
            let v = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0;
            sum_sq += (v as f64) * (v as f64);
            peak = peak.max(v.abs());
        }
        let mono_samples = sample_count * 2;
        let rms = (sum_sq / mono_samples as f64).sqrt();
        eprintln!(
            "zh audio: {} bytes, {} stereo frames ({:.2}s), rms={:.4}, peak={:.4}",
            audio.bytes.len(),
            sample_count,
            sample_count as f64 / 48_000.0,
            rms,
            peak
        );
        assert!(rms > 0.005, "output looks silent (rms={rms})");
        assert!(peak <= 1.0);

        // 同一引擎重复合成：确定性 RNG + 无残留 KV 状态 → 字节完全一致。
        let again = engine
            .synthesize(&request("你好，欢迎使用本地配音。", "Junhao"))
            .expect("real MOSS synthesis repeat");
        assert_eq!(audio.bytes, again.bytes);

        let en = engine
            .synthesize(&request("Hello, this is a test of local speech synthesis.", "Ava"))
            .expect("real MOSS synthesis en");
        let en_samples = (en.bytes.len() - 44) / 4;
        eprintln!(
            "en audio: {} bytes, {} stereo frames ({:.2}s)",
            en.bytes.len(),
            en_samples,
            en_samples as f64 / 48_000.0
        );
        assert!(en_samples > 4800);
    }
}
