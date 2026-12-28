//! MOSS-TTS-Nano 的元数据解析：`tts_browser_onnx_meta.json`、
//! `codec_browser_onnx_meta.json` 和 `browser_poc_manifest.json`。
//!
//! 这些 JSON 是模型包资产的一部分，清单校验（`deep::extension::manifest`）
//! 和引擎加载（`speech::moss`）共用这里的结构体与一致性校验，避免两边各解析
//! 一份。解析时忽略不认识的字段，图接口与参数（I/O 名、token id、码本大小、
//! 提示模板、生成默认值）全部从文件里读，不在宿主代码里写死具体模型的值。

use serde::Deserialize;
use std::collections::BTreeSet;

pub const MOSS_SAMPLE_RATE: u32 = 48_000;
pub const MOSS_CHANNELS: usize = 2;
/// 官方 voice clone 的单块文本 token 上限。
pub const MOSS_MAX_TEXT_TOKENS: usize = 75;

pub const LOCAL_FIXED_INPUT_NAMES: [&str; 4] = [
    "global_hidden",
    "repetition_seen_mask",
    "assistant_random_u",
    "audio_random_u",
];
pub const LOCAL_FIXED_OUTPUT_NAMES: [&str; 2] = ["should_continue", "frame_token_ids"];
pub const CODEC_ENCODE_INPUT_NAMES: [&str; 2] = ["waveform", "input_lengths"];
pub const CODEC_ENCODE_OUTPUT_NAMES: [&str; 2] = ["audio_codes", "audio_code_lengths"];
pub const CODEC_DECODE_INPUT_NAMES: [&str; 2] = ["audio_codes", "audio_code_lengths"];
pub const CODEC_DECODE_OUTPUT_NAMES: [&str; 2] = ["audio", "audio_lengths"];

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct TtsMeta {
    pub model_config: TtsModelConfig,
    pub onnx: TtsOnnxMeta,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct TtsModelConfig {
    pub n_vq: usize,
    pub row_width: usize,
    pub hidden_size: usize,
    pub global_layers: usize,
    pub vocab_size: usize,
    pub audio_codebook_sizes: Vec<usize>,
    pub audio_pad_token_id: i32,
    pub pad_token_id: i32,
    pub im_start_token_id: i32,
    pub im_end_token_id: i32,
    pub audio_start_token_id: i32,
    pub audio_end_token_id: i32,
    pub audio_user_slot_token_id: i32,
    pub audio_assistant_slot_token_id: i32,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct TtsOnnxMeta {
    pub prefill_output_names: Vec<String>,
    pub decode_input_names: Vec<String>,
    pub decode_output_names: Vec<String>,
    pub local_fixed_sampled_frame_input_names: Vec<String>,
    pub local_fixed_sampled_frame_output_names: Vec<String>,
    #[serde(default)]
    pub fixed_sampled_frame_constants: Option<FixedSamplingConstants>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct FixedSamplingConstants {
    pub text_temperature: f32,
    pub text_top_p: f32,
    pub text_top_k: i32,
    pub audio_temperature: f32,
    pub audio_top_p: f32,
    pub audio_top_k: i32,
    pub audio_repetition_penalty: f32,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct CodecMeta {
    pub codec_config: CodecConfig,
    pub onnx: CodecOnnxMeta,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct CodecConfig {
    pub sample_rate: u32,
    pub channels: usize,
    pub downsample_rate: usize,
    pub num_quantizers: usize,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct CodecOnnxMeta {
    pub encode_input_names: Vec<String>,
    pub encode_output_names: Vec<String>,
    pub decode_input_names: Vec<String>,
    pub decode_output_names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct PromptManifest {
    pub tts_config: PromptTtsConfig,
    pub prompt_templates: PromptTemplates,
    pub generation_defaults: GenerationDefaults,
    pub builtin_voices: Vec<BuiltinVoice>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct PromptTtsConfig {
    pub n_vq: usize,
    pub audio_pad_token_id: i32,
    pub pad_token_id: i32,
    pub im_start_token_id: i32,
    pub im_end_token_id: i32,
    pub audio_start_token_id: i32,
    pub audio_end_token_id: i32,
    pub audio_user_slot_token_id: i32,
    pub audio_assistant_slot_token_id: i32,
    pub audio_codebook_sizes: Vec<usize>,
    pub vocab_size: usize,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct PromptTemplates {
    pub user_prompt_prefix_token_ids: Vec<i32>,
    pub user_prompt_after_reference_token_ids: Vec<i32>,
    pub assistant_prompt_prefix_token_ids: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct GenerationDefaults {
    pub max_new_frames: usize,
    pub do_sample: bool,
    pub sample_mode: String,
    pub text_temperature: f32,
    pub text_top_p: f32,
    pub text_top_k: i32,
    pub audio_temperature: f32,
    pub audio_top_p: f32,
    pub audio_top_k: i32,
    pub audio_repetition_penalty: f32,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct BuiltinVoice {
    pub voice: String,
    pub display_name: String,
    pub group: String,
    pub audio_file: String,
    pub prompt_audio_codes: Vec<Vec<i32>>,
}

fn tokens_in_valid_range(field: &str, tokens: &[i32], vocab_size: usize) -> Result<(), String> {
    for &id in tokens {
        if id < 0 || id as usize >= vocab_size {
            return Err(format!(
                "{field} 里的 token id {id} 超出词表范围 0..{vocab_size}。"
            ));
        }
    }
    Ok(())
}

impl TtsMeta {
    pub fn validate(&self) -> Result<(), String> {
        let cfg = &self.model_config;
        if cfg.n_vq == 0 || cfg.n_vq > 64 {
            return Err(format!("ttsMeta.model_config.n_vq = {} 不合法（应在 1..64）。", cfg.n_vq));
        }
        if cfg.row_width != cfg.n_vq + 1 {
            return Err(format!(
                "ttsMeta.model_config.row_width = {}，应等于 n_vq + 1 = {}。",
                cfg.row_width,
                cfg.n_vq + 1
            ));
        }
        if cfg.hidden_size == 0 {
            return Err("ttsMeta.model_config.hidden_size 不能为 0。".into());
        }
        if cfg.global_layers == 0 || cfg.global_layers > 128 {
            return Err(format!(
                "ttsMeta.model_config.global_layers = {} 不合法。",
                cfg.global_layers
            ));
        }
        if cfg.vocab_size == 0 {
            return Err("ttsMeta.model_config.vocab_size 不能为 0。".into());
        }
        if cfg.audio_codebook_sizes.len() != cfg.n_vq {
            return Err(format!(
                "ttsMeta.model_config.audio_codebook_sizes 有 {} 项，应等于 n_vq = {}。",
                cfg.audio_codebook_sizes.len(),
                cfg.n_vq
            ));
        }
        let codebook = cfg.audio_codebook_sizes[0];
        if codebook == 0 {
            return Err("ttsMeta.model_config.audio_codebook_sizes 不能为 0。".into());
        }
        if cfg.audio_codebook_sizes.iter().any(|&size| size != codebook) {
            return Err("ttsMeta.model_config.audio_codebook_sizes 各通道大小不一致；当前引擎只支持统一码本大小。".into());
        }
        if codebook > i32::MAX as usize {
            return Err("ttsMeta.model_config.audio_codebook_sizes 过大。".into());
        }
        for (name, id) in [
            ("audio_pad_token_id", cfg.audio_pad_token_id),
            ("pad_token_id", cfg.pad_token_id),
            ("im_start_token_id", cfg.im_start_token_id),
            ("im_end_token_id", cfg.im_end_token_id),
            ("audio_start_token_id", cfg.audio_start_token_id),
            ("audio_end_token_id", cfg.audio_end_token_id),
            ("audio_user_slot_token_id", cfg.audio_user_slot_token_id),
            ("audio_assistant_slot_token_id", cfg.audio_assistant_slot_token_id),
        ] {
            if id < 0 || id as usize >= cfg.vocab_size {
                return Err(format!(
                    "ttsMeta.model_config.{name} = {id} 超出词表范围 0..{}。",
                    cfg.vocab_size
                ));
            }
        }

        let onnx = &self.onnx;
        if onnx.prefill_output_names.first().map(String::as_str) != Some("global_hidden") {
            return Err("ttsMeta.onnx.prefill_output_names 的第一项必须是 \"global_hidden\"。".into());
        }
        if onnx.decode_output_names.first().map(String::as_str) != Some("global_hidden") {
            return Err("ttsMeta.onnx.decode_output_names 的第一项必须是 \"global_hidden\"。".into());
        }
        if onnx.decode_input_names.len() < 2
            || onnx.decode_input_names[0] != "input_ids"
            || onnx.decode_input_names[1] != "past_valid_lengths"
        {
            return Err(
                "ttsMeta.onnx.decode_input_names 必须以 [\"input_ids\", \"past_valid_lengths\", …] 开头。".into(),
            );
        }
        let past_from = |names: &[String], label: &str| -> Result<BTreeSet<String>, String> {
            let mut out = BTreeSet::new();
            for name in names.iter().skip(1) {
                let Some(rest) = name.strip_prefix("present_") else {
                    return Err(format!(
                        "ttsMeta.onnx.{label} 里的缓存输出名「{name}」必须以 \"present_\" 开头。"
                    ));
                };
                let past = format!("past_{rest}");
                if !out.insert(past) {
                    return Err(format!("ttsMeta.onnx.{label} 里缓存输出名「{name}」重复。"));
                }
            }
            Ok(out)
        };
        let prefill_past = past_from(&onnx.prefill_output_names, "prefill_output_names")?;
        let decode_past = past_from(&onnx.decode_output_names, "decode_output_names")?;
        if prefill_past.is_empty() {
            return Err("ttsMeta.onnx 至少要有 global_hidden 之外的一层 KV 缓存输出。".into());
        }
        if prefill_past != decode_past {
            return Err("ttsMeta.onnx.prefill_output_names 与 decode_output_names 的 KV 缓存层不一致。".into());
        }
        let decode_input_past: BTreeSet<String> = onnx.decode_input_names.iter().skip(2).cloned().collect();
        if decode_input_past.len() != onnx.decode_input_names.len() - 2 {
            return Err("ttsMeta.onnx.decode_input_names 里有重复的 KV 缓存输入名。".into());
        }
        if decode_input_past != decode_past {
            return Err(
                "ttsMeta.onnx.decode_input_names 里 past_* 输入名和 decode_output_names 的 present_* 输出名对不上。".into(),
            );
        }

        let expected_local_in: Vec<String> = LOCAL_FIXED_INPUT_NAMES.iter().map(|s| s.to_string()).collect();
        if onnx.local_fixed_sampled_frame_input_names != expected_local_in {
            return Err(format!(
                "ttsMeta.onnx.local_fixed_sampled_frame_input_names 必须是 {LOCAL_FIXED_INPUT_NAMES:?}。"
            ));
        }
        let expected_local_out: Vec<String> = LOCAL_FIXED_OUTPUT_NAMES.iter().map(|s| s.to_string()).collect();
        if onnx.local_fixed_sampled_frame_output_names != expected_local_out {
            return Err(format!(
                "ttsMeta.onnx.local_fixed_sampled_frame_output_names 必须是 {LOCAL_FIXED_OUTPUT_NAMES:?}。"
            ));
        }
        if let Some(c) = &onnx.fixed_sampled_frame_constants {
            let values = [
                ("text_temperature", c.text_temperature),
                ("text_top_p", c.text_top_p),
                ("audio_temperature", c.audio_temperature),
                ("audio_top_p", c.audio_top_p),
                ("audio_repetition_penalty", c.audio_repetition_penalty),
            ];
            for (name, value) in values {
                if !value.is_finite() || value <= 0.0 {
                    return Err(format!(
                        "ttsMeta.onnx.fixed_sampled_frame_constants.{name} 必须是大于 0 的有限数。"
                    ));
                }
            }
            for (name, value) in [
                ("text_top_p", c.text_top_p),
                ("audio_top_p", c.audio_top_p),
            ] {
                if value > 1.0 {
                    return Err(format!(
                        "ttsMeta.onnx.fixed_sampled_frame_constants.{name} 不能超过 1。"
                    ));
                }
            }
            if c.text_top_k <= 0 || c.audio_top_k <= 0 {
                return Err("ttsMeta.onnx.fixed_sampled_frame_constants 的 top_k 必须大于 0。".into());
            }
        }
        Ok(())
    }
}

impl CodecMeta {
    pub fn validate(&self) -> Result<(), String> {
        let cfg = &self.codec_config;
        if cfg.sample_rate != MOSS_SAMPLE_RATE {
            return Err(format!(
                "codecMeta.codec_config.sample_rate = {}，目前 MOSS 引擎只支持 {MOSS_SAMPLE_RATE} Hz。",
                cfg.sample_rate
            ));
        }
        if cfg.channels != MOSS_CHANNELS {
            return Err(format!(
                "codecMeta.codec_config.channels = {}，目前 MOSS 引擎只支持 {MOSS_CHANNELS} 声道。",
                cfg.channels
            ));
        }
        if cfg.downsample_rate == 0 {
            return Err("codecMeta.codec_config.downsample_rate 不能为 0。".into());
        }
        if cfg.num_quantizers == 0 || cfg.num_quantizers > 64 {
            return Err(format!(
                "codecMeta.codec_config.num_quantizers = {} 不合法。",
                cfg.num_quantizers
            ));
        }
        let check_names = |field: &str, actual: &[String], expected: &[&str]| -> Result<(), String> {
            let actual_refs: Vec<&str> = actual.iter().map(String::as_str).collect();
            if actual_refs != expected {
                return Err(format!(
                    "codecMeta.onnx.{field} 必须是 {expected:?}，文件里是 {actual_refs:?}。"
                ));
            }
            Ok(())
        };
        check_names("encode_input_names", &self.onnx.encode_input_names, &CODEC_ENCODE_INPUT_NAMES)?;
        check_names("encode_output_names", &self.onnx.encode_output_names, &CODEC_ENCODE_OUTPUT_NAMES)?;
        check_names("decode_input_names", &self.onnx.decode_input_names, &CODEC_DECODE_INPUT_NAMES)?;
        check_names("decode_output_names", &self.onnx.decode_output_names, &CODEC_DECODE_OUTPUT_NAMES)?;
        Ok(())
    }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-4
}

impl PromptManifest {
    pub fn validate(&self, tts: &TtsMeta, codec: &CodecMeta) -> Result<(), String> {
        let cfg = &self.tts_config;
        let model = &tts.model_config;
        let mismatches: Vec<&str> = [
            ("n_vq", cfg.n_vq == model.n_vq),
            ("audio_pad_token_id", cfg.audio_pad_token_id == model.audio_pad_token_id),
            ("pad_token_id", cfg.pad_token_id == model.pad_token_id),
            ("im_start_token_id", cfg.im_start_token_id == model.im_start_token_id),
            ("im_end_token_id", cfg.im_end_token_id == model.im_end_token_id),
            ("audio_start_token_id", cfg.audio_start_token_id == model.audio_start_token_id),
            ("audio_end_token_id", cfg.audio_end_token_id == model.audio_end_token_id),
            ("audio_user_slot_token_id", cfg.audio_user_slot_token_id == model.audio_user_slot_token_id),
            (
                "audio_assistant_slot_token_id",
                cfg.audio_assistant_slot_token_id == model.audio_assistant_slot_token_id,
            ),
            ("audio_codebook_sizes", cfg.audio_codebook_sizes == model.audio_codebook_sizes),
            ("vocab_size", cfg.vocab_size == model.vocab_size),
        ]
        .into_iter()
        .filter_map(|(name, same)| if same { None } else { Some(name) })
        .collect();
        if !mismatches.is_empty() {
            return Err(format!(
                "promptManifest.tts_config 与 ttsMeta.model_config 不一致：{}。",
                mismatches.join("、")
            ));
        }
        if codec.codec_config.num_quantizers != model.n_vq {
            return Err(format!(
                "codecMeta.codec_config.num_quantizers = {}，与 ttsMeta.model_config.n_vq = {} 不一致。",
                codec.codec_config.num_quantizers, model.n_vq
            ));
        }

        let defaults = &self.generation_defaults;
        if defaults.max_new_frames == 0 || defaults.max_new_frames > 10_000 {
            return Err(format!(
                "promptManifest.generation_defaults.max_new_frames = {} 不在 1..10000 范围内。",
                defaults.max_new_frames
            ));
        }
        if defaults.sample_mode != "fixed" {
            return Err(format!(
                "promptManifest.generation_defaults.sample_mode = \"{}\"，目前只支持 \"fixed\" 采样模式。",
                defaults.sample_mode
            ));
        }
        if !defaults.do_sample {
            return Err("promptManifest.generation_defaults.do_sample = false；目前只支持固定采样图（do_sample = true）。".into());
        }
        for (name, value) in [
            ("text_temperature", defaults.text_temperature),
            ("text_top_p", defaults.text_top_p),
            ("audio_temperature", defaults.audio_temperature),
            ("audio_top_p", defaults.audio_top_p),
            ("audio_repetition_penalty", defaults.audio_repetition_penalty),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(format!(
                    "promptManifest.generation_defaults.{name} 必须是大于 0 的有限数。"
                ));
            }
        }
        if defaults.text_top_p > 1.0 || defaults.audio_top_p > 1.0 {
            return Err("promptManifest.generation_defaults 的 top_p 不能超过 1。".into());
        }
        if defaults.text_top_k <= 0 || defaults.audio_top_k <= 0 {
            return Err("promptManifest.generation_defaults 的 top_k 必须大于 0。".into());
        }
        if let Some(c) = &tts.onnx.fixed_sampled_frame_constants {
            for (name, a, b) in [
                ("text_temperature", defaults.text_temperature, c.text_temperature),
                ("text_top_p", defaults.text_top_p, c.text_top_p),
                ("audio_temperature", defaults.audio_temperature, c.audio_temperature),
                ("audio_top_p", defaults.audio_top_p, c.audio_top_p),
                (
                    "audio_repetition_penalty",
                    defaults.audio_repetition_penalty,
                    c.audio_repetition_penalty,
                ),
            ] {
                if !close(a, b) {
                    return Err(format!(
                        "promptManifest.generation_defaults.{name} 与 ttsMeta.onnx.fixed_sampled_frame_constants 不一致。"
                    ));
                }
            }
            for (name, a, b) in [
                ("text_top_k", defaults.text_top_k, c.text_top_k),
                ("audio_top_k", defaults.audio_top_k, c.audio_top_k),
            ] {
                if a != b {
                    return Err(format!(
                        "promptManifest.generation_defaults.{name} 与 ttsMeta.onnx.fixed_sampled_frame_constants 不一致。"
                    ));
                }
            }
        }

        let templates = &self.prompt_templates;
        tokens_in_valid_range(
            "promptManifest.prompt_templates.user_prompt_prefix_token_ids",
            &templates.user_prompt_prefix_token_ids,
            cfg.vocab_size,
        )?;
        tokens_in_valid_range(
            "promptManifest.prompt_templates.user_prompt_after_reference_token_ids",
            &templates.user_prompt_after_reference_token_ids,
            cfg.vocab_size,
        )?;
        tokens_in_valid_range(
            "promptManifest.prompt_templates.assistant_prompt_prefix_token_ids",
            &templates.assistant_prompt_prefix_token_ids,
            cfg.vocab_size,
        )?;

        if self.builtin_voices.is_empty() {
            return Err("promptManifest.builtin_voices 不能为空。".into());
        }
        let mut seen = BTreeSet::new();
        for voice in &self.builtin_voices {
            let id = voice.voice.as_str();
            if id.trim().is_empty() || id.trim() != id || id.chars().count() > 64 || id.chars().any(char::is_control) {
                return Err(format!(
                    "promptManifest.builtin_voices 里的音色名「{id}」不合法：不能为空、不能有首尾空白或控制字符，最长 64 个字符。"
                ));
            }
            if !seen.insert(id.to_string()) {
                return Err(format!(
                    "promptManifest.builtin_voices 里的音色名「{id}」重复了。"
                ));
            }
            if voice.prompt_audio_codes.is_empty() {
                return Err(format!(
                    "promptManifest.builtin_voices[{id}].prompt_audio_codes 不能为空。"
                ));
            }
            for (row_index, row) in voice.prompt_audio_codes.iter().enumerate() {
                if row.len() != model.n_vq {
                    return Err(format!(
                        "promptManifest.builtin_voices[{id}].prompt_audio_codes 第 {} 行有 {} 列，应为 n_vq = {}。",
                        row_index + 1,
                        row.len(),
                        model.n_vq
                    ));
                }
                for (channel, &token) in row.iter().enumerate() {
                    let size = model.audio_codebook_sizes[channel] as i32;
                    if token < 0 || token >= size {
                        return Err(format!(
                            "promptManifest.builtin_voices[{id}].prompt_audio_codes 第 {} 行第 {} 列 token {token} 超出码本范围 0..{size}。",
                            row_index + 1,
                            channel + 1
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// 该音色是否在 `builtin_voices` 里有内置提示码。
    pub fn builtin_voice(&self, id: &str) -> Option<&BuiltinVoice> {
        self.builtin_voices.iter().find(|voice| voice.voice == id)
    }
}

pub fn parse_tts_meta(bytes: &[u8]) -> Result<TtsMeta, String> {
    let meta: TtsMeta = serde_json::from_slice(bytes)
        .map_err(|e| format!("不是合法的 tts meta JSON：{e}"))?;
    meta.validate()?;
    Ok(meta)
}

pub fn parse_codec_meta(bytes: &[u8]) -> Result<CodecMeta, String> {
    let meta: CodecMeta = serde_json::from_slice(bytes)
        .map_err(|e| format!("不是合法的 codec meta JSON：{e}"))?;
    meta.validate()?;
    Ok(meta)
}

pub fn parse_prompt_manifest(
    bytes: &[u8],
    tts: &TtsMeta,
    codec: &CodecMeta,
) -> Result<PromptManifest, String> {
    let manifest: PromptManifest = serde_json::from_slice(bytes)
        .map_err(|e| format!("不是合法的 prompt manifest JSON：{e}"))?;
    manifest.validate(tts, codec)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tts_meta() -> serde_json::Value {
        let mut outputs = vec![json!("global_hidden")];
        for i in 0..2 {
            outputs.push(json!(format!("present_key_{i}")));
            outputs.push(json!(format!("present_value_{i}")));
        }
        let mut decode_inputs = vec![json!("input_ids"), json!("past_valid_lengths")];
        for i in 0..2 {
            decode_inputs.push(json!(format!("past_key_{i}")));
            decode_inputs.push(json!(format!("past_value_{i}")));
        }
        let sizes = vec![1024; 16];
        json!({
            "model_config": {
                "n_vq": 16,
                "row_width": 17,
                "hidden_size": 768,
                "global_layers": 2,
                "vocab_size": 16384,
                "audio_codebook_sizes": sizes,
                "audio_pad_token_id": 1024,
                "pad_token_id": 3,
                "im_start_token_id": 4,
                "im_end_token_id": 5,
                "audio_start_token_id": 6,
                "audio_end_token_id": 7,
                "audio_user_slot_token_id": 8,
                "audio_assistant_slot_token_id": 9
            },
            "onnx": {
                "prefill_output_names": outputs,
                "decode_input_names": decode_inputs,
                "decode_output_names": outputs_clone(&outputs),
                "local_fixed_sampled_frame_input_names": LOCAL_FIXED_INPUT_NAMES,
                "local_fixed_sampled_frame_output_names": LOCAL_FIXED_OUTPUT_NAMES
            }
        })
    }

    fn outputs_clone(v: &[serde_json::Value]) -> Vec<serde_json::Value> {
        v.to_vec()
    }

    fn sample_codec_meta() -> serde_json::Value {
        json!({
            "codec_config": { "sample_rate": 48000, "channels": 2, "downsample_rate": 3840, "num_quantizers": 16 },
            "onnx": {
                "encode_input_names": CODEC_ENCODE_INPUT_NAMES,
                "encode_output_names": CODEC_ENCODE_OUTPUT_NAMES,
                "decode_input_names": CODEC_DECODE_INPUT_NAMES,
                "decode_output_names": CODEC_DECODE_OUTPUT_NAMES
            }
        })
    }

    fn sample_prompt_manifest() -> serde_json::Value {
        json!({
            "tts_config": {
                "n_vq": 16,
                "audio_pad_token_id": 1024,
                "pad_token_id": 3,
                "im_start_token_id": 4,
                "im_end_token_id": 5,
                "audio_start_token_id": 6,
                "audio_end_token_id": 7,
                "audio_user_slot_token_id": 8,
                "audio_assistant_slot_token_id": 9,
                "audio_codebook_sizes": vec![1024; 16],
                "vocab_size": 16384
            },
            "prompt_templates": {
                "user_prompt_prefix_token_ids": [1, 2],
                "user_prompt_after_reference_token_ids": [3, 4],
                "assistant_prompt_prefix_token_ids": [5]
            },
            "generation_defaults": {
                "max_new_frames": 375,
                "do_sample": true,
                "sample_mode": "fixed",
                "text_temperature": 1.0,
                "text_top_p": 1.0,
                "text_top_k": 50,
                "audio_temperature": 0.8,
                "audio_top_p": 0.95,
                "audio_top_k": 25,
                "audio_repetition_penalty": 1.2
            },
            "builtin_voices": [{
                "voice": "Junhao",
                "display_name": "CN 欢迎关注模思智能",
                "group": "Chinese Male",
                "audio_file": "zh_1.wav",
                "prompt_audio_codes": [vec![1; 16], vec![2; 16]]
            }]
        })
    }

    #[test]
    fn sample_metas_validate_and_parse() {
        let tts: TtsMeta = parse_tts_meta(&serde_json::to_vec(&sample_tts_meta()).unwrap()).unwrap();
        let codec: CodecMeta =
            parse_codec_meta(&serde_json::to_vec(&sample_codec_meta()).unwrap()).unwrap();
        let prompt: PromptManifest = parse_prompt_manifest(
            &serde_json::to_vec(&sample_prompt_manifest()).unwrap(),
            &tts,
            &codec,
        )
        .unwrap();
        assert_eq!(prompt.builtin_voices.len(), 1);
        assert!(prompt.builtin_voice("Junhao").is_some());
        assert!(prompt.builtin_voice("Missing").is_none());
    }

    #[test]
    fn mismatched_kv_names_and_sample_rate_are_rejected() {
        let mut value = sample_tts_meta();
        value["onnx"]["decode_input_names"][2] = json!("past_key_9");
        let err = parse_tts_meta(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(err.contains("past_*"), "unexpected error: {err}");

        let mut value = sample_codec_meta();
        value["codec_config"]["sample_rate"] = json!(24000);
        let err = parse_codec_meta(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(err.contains("48000"), "unexpected error: {err}");
    }

    #[test]
    fn prompt_manifest_rejects_unknown_mode_and_bad_codes() {
        let tts: TtsMeta = parse_tts_meta(&serde_json::to_vec(&sample_tts_meta()).unwrap()).unwrap();
        let codec: CodecMeta =
            parse_codec_meta(&serde_json::to_vec(&sample_codec_meta()).unwrap()).unwrap();
        let mut value = sample_prompt_manifest();
        value["generation_defaults"]["sample_mode"] = json!("full");
        let err = parse_prompt_manifest(&serde_json::to_vec(&value).unwrap(), &tts, &codec)
            .unwrap_err();
        assert!(err.contains("fixed"), "unexpected error: {err}");

        let mut value = sample_prompt_manifest();
        value["builtin_voices"][0]["prompt_audio_codes"][0][0] = json!(1024);
        let err = parse_prompt_manifest(&serde_json::to_vec(&value).unwrap(), &tts, &codec)
            .unwrap_err();
        assert!(err.contains("码本"), "unexpected error: {err}");
    }
}
