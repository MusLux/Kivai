//! SenseVoiceSmall 的 ONNX 前端/解码器。
//!
//! 移植自 `transcribe-rs` 0.3.12（MIT，见 SenseVoice 扩展包内的 `NOTICE.txt`）
//! 的 SenseVoice 实现，去掉 ndarray/whisper 等无关依赖，直接复用 Kivai 已有的
//! `ort` 2.0.0-rc.15 环境和 `embedding::builtin` 里那个全进程唯一的 ORT Environment。
//!
//! 处理链固定为：fbank(80) → LFR(7,6) → CMVN → ONNX 前向 → CTC 贪心解码 →
//! 词表映射。模型元数据（采样归一化、语种 id、ITN id、CMVN 参数）都从 ONNX
//! `metadata_props` 读，和 transcribe-rs 一致；导出工具不同也能自适应。

use crate::deep::extension::manifest::VoiceSpec;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use std::collections::HashMap;
use std::path::Path;

use super::engine::{VoiceEngine, VoiceResult};

const SAMPLE_RATE: usize = 16_000;
const NUM_MELS: usize = 80;
const FRAME_LENGTH: usize = 400;
const FRAME_SHIFT: usize = 160;
const FFT_SIZE: usize = 512;
const FFT_BINS: usize = FFT_SIZE / 2 + 1;
const PRE_EMPHASIS: f32 = 0.97;
const F_MIN: f32 = 20.0;

/// 载入后的 SenseVoice 会话。
pub struct SenseVoice {
    session: Session,
    input_names: Vec<String>,
    meta: Meta,
    tokens: Vec<String>,
    window: Vec<f32>,
    filterbank: Vec<f32>,
}

struct Meta {
    vocab_size: usize,
    blank_id: i64,
    lfr_window: usize,
    lfr_shift: usize,
    normalize_samples: bool,
    with_itn_id: i32,
    without_itn_id: i32,
    lang_ids: HashMap<String, i32>,
    neg_mean: Vec<f32>,
    inv_stddev: Vec<f32>,
}

impl SenseVoice {
    pub fn load(
        env: &'static ort::environment::Environment,
        model: &Path,
        tokens_path: &Path,
    ) -> Result<Self, String> {
        let session = Session::builder(env)
            .map_err(|e| format!("创建语音识别会话失败：{e}"))?
            .with_intra_threads(
                std::thread::available_parallelism()
                    .map(|n| (n.get() / 2).clamp(1, 4))
                    .unwrap_or(2),
            )
            .map_err(|e| format!("设置语音识别线程数失败：{e}"))?
            .commit_from_file(model)
            .map_err(|e| format!("加载语音模型失败（{}）：{e}", model.display()))?;

        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|input| input.name().to_string())
            .collect();
        if input_names.len() != 4 {
            return Err(format!(
                "这个语音模型有 {} 个输入，不像标准的 SenseVoice 导出（应有 4 个：\
                 x / x_length / language / text_norm）。",
                input_names.len()
            ));
        }

        let meta = Meta::from_session(&session)?;
        let tokens = load_tokens(tokens_path)?;
        if tokens.len() < meta.vocab_size {
            return Err(format!(
                "词表只有 {} 项，模型要求 {}-{} 项。",
                tokens.len(),
                meta.vocab_size,
                meta.vocab_size - 1
            ));
        }

        let window = hamming_window(FRAME_LENGTH);
        let filterbank = mel_filterbank(NUM_MELS, FFT_SIZE, SAMPLE_RATE as f32, F_MIN);

        Ok(Self {
            session,
            input_names,
            meta,
            tokens,
            window,
            filterbank,
        })
    }

    fn infer(&mut self, samples: &[f32], spec: &VoiceSpec) -> Result<VoiceResult, String> {
        let language = if spec.language.is_empty() {
            "auto"
        } else {
            spec.language.as_str()
        };
        let language_id = *self
            .meta
            .lang_ids
            .get(language)
            .ok_or_else(|| format!("模型不认识语种「{language}」。"))?;

        let mut frames = self.fbank(samples);
        frames = apply_lfr(
            &frames,
            NUM_MELS,
            self.meta.lfr_window,
            self.meta.lfr_shift,
        );
        if frames.is_empty() {
            return Ok(VoiceResult::default());
        }
        let dim = NUM_MELS * self.meta.lfr_window;
        if self.meta.neg_mean.len() == dim && self.meta.inv_stddev.len() == dim {
            for row in frames.chunks_mut(dim) {
                for (index, value) in row.iter_mut().enumerate() {
                    *value = (*value + self.meta.neg_mean[index]) * self.meta.inv_stddev[index];
                }
            }
        }

        let frame_count = frames.len() / dim;
        let feature = Tensor::<f32>::from_array((
            vec![1i64, frame_count as i64, dim as i64],
            frames,
        ))
        .map_err(|e| format!("构造语音特征张量失败：{e}"))?;
        let lengths = Tensor::<i32>::from_array((vec![1i64], vec![frame_count as i32]))
            .map_err(|e| format!("构造语音长度张量失败：{e}"))?;
        let language_tensor = Tensor::<i32>::from_array((vec![1i64], vec![language_id]))
            .map_err(|e| format!("构造语种张量失败：{e}"))?;
        let text_norm_id = if spec.itn {
            self.meta.with_itn_id
        } else {
            self.meta.without_itn_id
        };
        let text_norm = Tensor::<i32>::from_array((vec![1i64], vec![text_norm_id]))
            .map_err(|e| format!("构造文本规整张量失败：{e}"))?;

        // 显式标注元素类型：`Tensor` 的 `Into` 有多条候选，靠 `vec!` 字面量
        // 推不出来。`SessionInputValue` 的 `Owned` 持有张量，正合适。
        let feeds: Vec<(&str, SessionInputValue<'_>)> = vec![
            (self.input_names[0].as_str(), feature.into()),
            (self.input_names[1].as_str(), lengths.into()),
            (self.input_names[2].as_str(), language_tensor.into()),
            (self.input_names[3].as_str(), text_norm.into()),
        ];
        // `outputs` 借着 `self.session` 的独占借用，而解码结果又要借 `&self`
        // 的 `tokens`；把解码包进一个块里，让 `outputs` 先落地析构，再调 `decode`。
        let ids = {
            let outputs = self
                .session
                .run(feeds)
                .map_err(|e| format!("语音识别推理失败：{e}"))?;
            let (shape, logits) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("读取语音识别输出失败：{e}"))?;
            if shape.len() != 3 || shape[0] != 1 {
                return Err(format!("语音识别输出维度不对：{shape:?}。"));
            }
            // SenseVoice 的输出比输入多 4 帧（语言/情感/事件那几个前缀标记）。
            // transcribe-rs 也是按 `输入帧数 + 4` 截断的；多出来的尾部不参与解码。
            let time_steps = (shape[1].max(0) as usize).min(frame_count + 4);
            let vocab = shape[2].max(0) as usize;
            if logits.len() < time_steps.saturating_mul(vocab) {
                return Err("语音识别输出长度和维度对不上。".into());
            }
            ctc_decode(logits, time_steps, vocab, self.meta.blank_id)
        };
        Ok(self.decode(&ids))
    }

    fn fbank(&self, samples: &[f32]) -> Vec<f32> {
        // SenseVoice 的输入是未归一化的 16-bit 量级样本；多通道和重采样已在
        // `audio` 那层做完，这里只做幅度映射。
        let scale = if self.meta.normalize_samples {
            1.0
        } else {
            32768.0
        };
        if samples.len() < FRAME_LENGTH {
            return Vec::new();
        }
        let frame_count = 1 + (samples.len() - FRAME_LENGTH) / FRAME_SHIFT;
        let mut out = Vec::with_capacity(frame_count * NUM_MELS);
        let mut frame = vec![0.0f32; FRAME_LENGTH];
        let mut re = vec![0.0f32; FFT_SIZE];
        let mut im = vec![0.0f32; FFT_SIZE];

        for index in 0..frame_count {
            let start = index * FRAME_SHIFT;
            for (j, slot) in frame.iter_mut().enumerate() {
                *slot = samples[start + j] * scale;
            }
            for j in (1..FRAME_LENGTH).rev() {
                frame[j] -= PRE_EMPHASIS * frame[j - 1];
            }
            frame[0] *= 1.0 - PRE_EMPHASIS;
            for j in 0..FRAME_LENGTH {
                frame[j] *= self.window[j];
            }

            re[..FRAME_LENGTH].copy_from_slice(&frame);
            for value in re.iter_mut().skip(FRAME_LENGTH) {
                *value = 0.0;
            }
            im.fill(0.0);
            fft_in_place(&mut re, &mut im);

            let mut power = [0.0f32; FFT_BINS];
            for bin in 0..FFT_BINS {
                power[bin] = re[bin] * re[bin] + im[bin] * im[bin];
            }
            for mel in 0..NUM_MELS {
                let bank = &self.filterbank[mel * FFT_BINS..(mel + 1) * FFT_BINS];
                let mut energy = 0.0f32;
                for bin in 0..FFT_BINS {
                    energy += bank[bin] * power[bin];
                }
                out.push(energy.max(1.0e-10).ln());
            }
        }
        out
    }

    fn decode(&self, ids: &[i64]) -> VoiceResult {
        decode_tokens(&self.tokens, ids)
    }
}

impl VoiceEngine for SenseVoice {
    fn transcribe(&mut self, samples: &[f32], spec: &VoiceSpec) -> Result<VoiceResult, String> {
        self.infer(samples, spec)
    }
}

/// 把一个 id 映射成标签名（去掉 `<|...|>` 外壳）；取不到返回空串。
fn tag_of(tokens: &[String], id: i64) -> String {
    if id < 0 {
        return String::new();
    }
    let Some(token) = tokens.get(id as usize) else {
        return String::new();
    };
    token
        .trim()
        .trim_start_matches("<|")
        .trim_end_matches("|>")
        .trim()
        .to_string()
}

/// SentencePiece 的 `▁` 换成空格之后：中文之间不保留空格（`▁你好▁世界` →
/// `你好世界`），挨着拉丁字母/数字的空格保留（`▁hello▁world` → `hello world`）。
fn collapse_cjk_spaces(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    for (index, &c) in chars.iter().enumerate() {
        if c != ' ' {
            out.push(c);
            continue;
        }
        if out.ends_with(' ') {
            continue;
        }
        let prev = out.chars().last();
        let next = chars[index + 1..].iter().find(|&&ch| ch != ' ').copied();
        let latin = |ch: Option<char>| ch.is_some_and(|ch| ch.is_ascii_alphanumeric());
        if !latin(prev) && !latin(next) {
            continue;
        }
        out.push(' ');
    }
    out
}

/// 把 CTC 解码出的 id 序列拆成正文和标签。
///
/// 前 4 个 token 是语言 / 情感 / 事件 / 文本规整标记，正文从第 5 个开始。
fn decode_tokens(tokens: &[String], ids: &[i64]) -> VoiceResult {
    let language = ids.first().map(|&id| tag_of(tokens, id)).unwrap_or_default();
    let emotion = ids.get(1).map(|&id| tag_of(tokens, id)).unwrap_or_default();
    let mut events: Vec<String> = Vec::new();
    for &id in ids.iter().take(4).skip(2) {
        let tag = tag_of(tokens, id);
        // 没有事件的段也会给 `<|Speech|>` / `<|Event_UNK|>` 之类的占位，不算事件。
        if tag.is_empty()
            || matches!(
                tag.as_str(),
                "Speech" | "Event_UNK" | "nospeech" | "BGM_UNK" | "woitn" | "withitn"
            )
        {
            continue;
        }
        if !events.contains(&tag) {
            events.push(tag);
        }
    }

    let mut text = String::new();
    let mut last_id: Option<i64> = None;
    for &id in ids.iter().skip(4) {
        if id < 0 {
            continue;
        }
        // 真正的推理路径已经在 CTC 解码里并掉了连续重复；这里再挡一次，
        // 免得任何直传的 id 序列把同一个字重复拼进去。
        if last_id == Some(id) {
            continue;
        }
        last_id = Some(id);
        if let Some(token) = tokens.get(id as usize) {
            text.push_str(&token.replace('\u{2581}', " "));
        }
    }
    let text = collapse_cjk_spaces(&text).trim().to_string().replace(" '", "'");

    // 语言位是 nospeech 表示这一段没人说话，这时情感/事件标签没有意义。
    if language == "nospeech" {
        return VoiceResult {
            text,
            language: String::new(),
            emotion: String::new(),
            events: Vec::new(),
        };
    }
    let emotion = if matches!(emotion.as_str(), "" | "EMO_UNKNOWN") {
        String::new()
    } else {
        emotion
    };
    let language = if language == "auto" || language == "nospeech" {
        String::new()
    } else {
        language
    };
    VoiceResult {
        text,
        language,
        emotion,
        events,
    }
}

impl Meta {
    fn from_session(session: &Session) -> Result<Self, String> {
        let metadata = session
            .metadata()
            .map_err(|e| format!("读取语音模型元数据失败：{e}"))?;
        let get = |key: &str| metadata.custom(key).filter(|value| !value.is_empty());

        let vocab_size = get("vocab_size")
            .ok_or_else(|| "语音模型缺少 vocab_size 元数据。".to_string())?
            .parse::<usize>()
            .map_err(|e| format!("vocab_size 不是整数：{e}"))?;
        let read_i32 = |key: &str, default: i32| -> Result<i32, String> {
            match get(key) {
                Some(value) => value
                    .parse::<i32>()
                    .map_err(|e| format!("{key} 不是整数：{e}")),
                None => Ok(default),
            }
        };

        let blank_id = read_i32("blank_id", 0)? as i64;
        let lfr_window = read_i32("lfr_window_size", 7)?.max(1) as usize;
        let lfr_shift = read_i32("lfr_window_shift", 6)?.max(1) as usize;
        let normalize_samples = read_i32("normalize_samples", 0)? != 0;
        let with_itn_id = read_i32("with_itn", 14)?;
        let without_itn_id = read_i32("without_itn", 15)?;

        let mut lang_ids = HashMap::new();
        for (language, key) in [
            ("auto", "lang_auto"),
            ("zh", "lang_zh"),
            ("en", "lang_en"),
            ("ja", "lang_ja"),
            ("ko", "lang_ko"),
            ("yue", "lang_yue"),
        ] {
            if let Ok(id) = read_i32(key, -1) {
                if id >= 0 {
                    lang_ids.insert(language.to_string(), id);
                }
            }
        }
        if lang_ids.is_empty() {
            lang_ids = HashMap::from([
                ("auto".to_string(), 0),
                ("zh".to_string(), 3),
                ("en".to_string(), 4),
                ("yue".to_string(), 7),
                ("ja".to_string(), 11),
                ("ko".to_string(), 12),
            ]);
        }

        let neg_mean = parse_floats(get("neg_mean"));
        let inv_stddev = parse_floats(get("inv_stddev"));

        Ok(Self {
            vocab_size,
            blank_id,
            lfr_window,
            lfr_shift,
            normalize_samples,
            with_itn_id,
            without_itn_id,
            lang_ids,
            neg_mean,
            inv_stddev,
        })
    }
}

fn parse_floats(value: Option<String>) -> Vec<f32> {
    value
        .map(|value| {
            value
                .split(',')
                .filter_map(|part| part.trim().parse::<f32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn load_tokens(path: &Path) -> Result<Vec<String>, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("读取语音词表失败（{}）：{e}", path.display()))?;
    let mut entries: Vec<(usize, String)> = Vec::new();
    let mut max_id = 0usize;
    for line in content.lines() {
        // 行尾的 `\r` 和多余空格会让 id 解析失败，先修掉（词表可能是 CRLF）。
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.rsplitn(2, |c: char| c.is_whitespace());
        let Some(id) = parts.next() else { continue };
        let Some(token) = parts.next() else { continue };
        let Ok(id) = id.parse::<usize>() else { continue };
        max_id = max_id.max(id);
        entries.push((id, token.to_string()));
    }
    if entries.is_empty() {
        return Err("语音词表是空的。".into());
    }
    let mut tokens = vec![String::new(); max_id + 1];
    for (id, token) in entries {
        tokens[id] = token;
    }
    Ok(tokens)
}

fn hamming_window(length: usize) -> Vec<f32> {
    (0..length)
        .map(|index| {
            0.54 - 0.46
                * (2.0 * std::f32::consts::PI * index as f32 / (length as f32 - 1.0)).cos()
        })
        .collect()
}

/// Power-of-two FFT，原地计算（radix-2，迭代版）。
fn fft_in_place(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two());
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
        let angle = -2.0 * std::f32::consts::PI / len as f32;
        let (wlen_re, wlen_im) = (angle.cos(), angle.sin());
        for start in (0..n).step_by(len) {
            let (mut wr, mut wi) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (ur, ui) = (re[start + k], im[start + k]);
                let (vr0, vi0) = (re[start + k + len / 2], im[start + k + len / 2]);
                let vr = vr0 * wr - vi0 * wi;
                let vi = vr0 * wi + vi0 * wr;
                re[start + k] = ur + vr;
                im[start + k] = ui + vi;
                re[start + k + len / 2] = ur - vr;
                im[start + k + len / 2] = ui - vi;
                let next_wr = wr * wlen_re - wi * wlen_im;
                wi = wr * wlen_im + wi * wlen_re;
                wr = next_wr;
            }
        }
        len <<= 1;
    }
}

/// 和 transcribe-rs 相同的三角 mel 滤波器组，形状 `[num_mels, FFT_BINS]`。
fn mel_filterbank(num_mels: usize, fft_size: usize, sample_rate: f32, low_freq: f32) -> Vec<f32> {
    let high_freq = sample_rate / 2.0;
    let mel_low = hz_to_mel(low_freq);
    let mel_high = hz_to_mel(high_freq);
    let points = num_mels + 2;
    let bins: Vec<f32> = (0..points)
        .map(|index| {
            let mel = mel_low + (mel_high - mel_low) * index as f32 / (points - 1) as f32;
            mel_to_hz(mel) * fft_size as f32 / sample_rate
        })
        .collect();

    let mut banks = vec![0.0f32; num_mels * FFT_BINS];
    for mel in 0..num_mels {
        let (left, center, right) = (bins[mel], bins[mel + 1], bins[mel + 2]);
        for bin in 0..FFT_BINS {
            let k = bin as f32;
            let value = if k > left && k < center {
                (k - left) / (center - left)
            } else if k >= center && k < right {
                (right - k) / (right - center)
            } else {
                0.0
            };
            banks[mel * FFT_BINS + bin] = value;
        }
    }
    banks
}

fn hz_to_mel(hz: f32) -> f32 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

fn mel_to_hz(mel: f32) -> f32 {
    700.0 * ((mel / 1127.0).exp() - 1.0)
}

/// LFR：把连续 `window` 帧拼成一行；不足一窗的尾巴丢掉（和 transcribe-rs 一致）。
fn apply_lfr(features: &[f32], dim: usize, window: usize, shift: usize) -> Vec<f32> {
    if dim == 0 || window == 0 || shift == 0 {
        return Vec::new();
    }
    let frames = features.len() / dim;
    if frames < window {
        return Vec::new();
    }
    let out_frames = (frames - window) / shift + 1;
    let out_dim = dim * window;
    let mut out = Vec::with_capacity(out_frames * out_dim);
    for index in 0..out_frames {
        let start = index * shift;
        out.extend_from_slice(&features[start * dim..(start + window) * dim]);
    }
    out
}

fn ctc_decode(logits: &[f32], time_steps: usize, vocab: usize, blank_id: i64) -> Vec<i64> {
    let mut ids = Vec::new();
    let mut previous = -1i64;
    for step in 0..time_steps {
        let row = &logits[step * vocab..(step + 1) * vocab];
        let mut best = 0usize;
        let mut best_value = f32::NEG_INFINITY;
        for (index, &value) in row.iter().enumerate() {
            if value > best_value {
                best_value = value;
                best = index;
            }
        }
        let id = best as i64;
        if id != blank_id && id != previous {
            ids.push(id);
        }
        previous = id;
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_matches_a_naive_dft() {
        let n = 8usize;
        let input: Vec<f32> = (0..n).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut re = input.clone();
        let mut im = vec![0.0f32; n];
        fft_in_place(&mut re, &mut im);
        for k in 0..n {
            let mut expect_re = 0.0f32;
            let mut expect_im = 0.0f32;
            for (t, &value) in input.iter().enumerate() {
                let angle = -2.0 * std::f32::consts::PI * k as f32 * t as f32 / n as f32;
                expect_re += value * angle.cos();
                expect_im += value * angle.sin();
            }
            assert!((re[k] - expect_re).abs() < 1e-4, "re[{k}]");
            assert!((im[k] - expect_im).abs() < 1e-4, "im[{k}]");
        }
    }

    #[test]
    fn ctc_drops_blanks_and_repeats() {
        let vocab = 3usize;
        // blank = 0；帧序列 1,1,0,2,2,1 → 1,2,1
        let mut logits = Vec::new();
        for token in [1usize, 1, 0, 2, 2, 1] {
            let mut row = vec![0.0f32; vocab];
            row[token] = 10.0;
            logits.extend(row);
        }
        assert_eq!(ctc_decode(&logits, 6, vocab, 0), vec![1, 2, 1]);
    }

    #[test]
    fn lfr_stacks_frames_in_order() {
        let frames = (0..3).flat_map(|i| vec![i as f32; 2]).collect::<Vec<_>>();
        let out = apply_lfr(&frames, 2, 2, 1);
        // 2 帧一窗、步长 1：两窗，每窗 4 个数。
        assert_eq!(out, vec![0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 2.0, 2.0]);
    }

    fn vocab() -> Vec<String> {
        vec![
            "<|nospeech|>".into(),
            "<|NEUTRAL|>".into(),
            "<|Speech|>".into(),
            "<|woitn|>".into(),
            "<|zh|>".into(),
            "<|HAPPY|>".into(),
            "<|BGM|>".into(),
            "<|Laughter|>".into(),
            "▁你好".into(),
            "▁世界".into(),
            "▁".into(),
            "<|EMO_UNKNOWN|>".into(),
        ]
    }

    #[test]
    fn decode_splits_prefix_tags_from_text() {
        let tokens = vocab();
        let result = decode_tokens(&tokens, &[4, 5, 6, 3, 8, 8, 9, 10]);
        assert_eq!(result.text, "你好世界");
        assert_eq!(result.language, "zh");
        assert_eq!(result.emotion, "HAPPY");
        assert_eq!(result.events, vec!["BGM".to_string()]);
    }

    #[test]
    fn decode_ignores_placeholder_event_and_unknown_emotion() {
        let tokens = vocab();
        let result = decode_tokens(&tokens, &[4, 11, 2, 3, 8]);
        assert_eq!(result.text, "你好");
        assert!(result.emotion.is_empty());
        assert!(result.events.is_empty());
    }

    #[test]
    fn decode_no_speech_drops_all_tags() {
        let tokens = vocab();
        let result = decode_tokens(&tokens, &[0, 11, 2, 3]);
        assert!(result.text.is_empty());
        assert!(result.language.is_empty());
        assert!(result.emotion.is_empty());
        assert!(result.events.is_empty());
    }
}
