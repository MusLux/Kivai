//! 音频客观数据 + 报告文本。
//!
//! 给模型的东西只有三类：**转写正文**、**音频客观数据**（峰值/RMS/削波/底噪/
//! 静音/语音活动/语速估算）、**语音标签**（语种/情感/背景事件，只有本机
//! SenseVoice 给得出）。这里不写「好/坏/评分/建议」——判断好坏是模型的事，
//! 工具只把原始数据摆出来。
//!
//! 所有分析都在 16 kHz 单声道 PCM 上做（调用方先重采样）。

use super::engine::VoiceResult;
use super::file_audio::{format_clock, WavInfo};

/// 分析帧长：20 ms @ 16 kHz。
const FRAME_SAMPLES: usize = 320;
/// 采样率。进入这里的 PCM 已经由 [`super::audio::to_target_rate`] 统一过。
const SAMPLE_RATE: usize = 16_000;
/// 低于这个 dBFS 的值按底噪/数字静默算，避免 `log10(0)`。
const DB_FLOOR: f32 = -120.0;
/// 帧能量比底噪高这么多才算「有声」，再低就全被当成语音了。
const VOICED_OVER_NOISE_DB: f32 = 8.0;
/// 不管底噪多低，至少要比这个响才算有声（纯数字静音里的一点噪声）。
const VOICED_FLOOR_DB: f32 = -60.0;
/// 两段有声帧之间短暂停顿不超过 300 ms 就并成同一段语音。
const MERGE_GAP_FRAMES: usize = 15;
/// 短于 80 ms 的「语音段」丢掉（咔哒声）。
const MIN_SEGMENT_FRAMES: usize = 4;
/// 模型单次可用的单段最长音频：30 秒。
pub const MAX_CHUNK_SECONDS: usize = 30;
const MAX_CHUNK_SAMPLES: usize = SAMPLE_RATE * MAX_CHUNK_SECONDS;
/// 切段时在最后 6 秒里找最安静的位置，避免把正在说的字切成两半。
const SPLIT_SEARCH_SAMPLES: usize = SAMPLE_RATE * 6;
/// 找切点时看的小窗：300 ms。
const SPLIT_WINDOW_SAMPLES: usize = SAMPLE_RATE * 300 / 1000;
const SPLIT_STEP_SAMPLES: usize = 320;
/// 转写正文最多给这么多字；再多就截断并注明原文长度。
pub const TRANSCRIPT_MAX_CHARS: usize = 50_000;

/// 一段音频的客观数据（不含任何好坏判断）。
#[derive(Clone, Debug, PartialEq)]
pub struct SpeechProfile {
    pub duration_ms: u64,
    pub peak_dbfs: f32,
    pub rms_dbfs: f32,
    pub noise_floor_dbfs: f32,
    /// |采样| ≥ 0.999 的采样占比。
    pub clipping_ratio: f32,
    /// 低于语音阈值（静音/背景）的帧占比。
    pub silence_ratio: f32,
    pub speech_ms: u64,
    pub speech_segments: u32,
    pub speech_ratio: f32,
}

fn db(value: f32) -> f32 {
    if value <= 1e-6 {
        DB_FLOOR
    } else {
        (20.0 * value.log10()).max(DB_FLOOR)
    }
}

fn percentile(sorted: &[f32], fraction: f32) -> f32 {
    if sorted.is_empty() {
        return DB_FLOOR;
    }
    let index = ((sorted.len() - 1) as f32 * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// 对 16 kHz 单声道 PCM 做客观分析。空输入返回全零/底噪值。
pub fn analyze(pcm: &[f32]) -> SpeechProfile {
    if pcm.is_empty() {
        return SpeechProfile {
            duration_ms: 0,
            peak_dbfs: DB_FLOOR,
            rms_dbfs: DB_FLOOR,
            noise_floor_dbfs: DB_FLOOR,
            clipping_ratio: 0.0,
            silence_ratio: 1.0,
            speech_ms: 0,
            speech_segments: 0,
            speech_ratio: 0.0,
        };
    }
    let len = pcm.len();
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    let mut clipped = 0usize;
    for &sample in pcm {
        let abs = sample.abs();
        if abs > peak {
            peak = abs;
        }
        if abs >= 0.999 {
            clipped += 1;
        }
        sum_sq += f64::from(sample) * f64::from(sample);
    }
    let rms = (sum_sq / len as f64).sqrt() as f32;

    // 每 20 ms 一帧的 dBFS。
    let mut frame_db: Vec<f32> = Vec::with_capacity(len / FRAME_SAMPLES + 1);
    let mut frame_weight_ms: Vec<u64> = Vec::with_capacity(len / FRAME_SAMPLES + 1);
    for frame in pcm.chunks(FRAME_SAMPLES) {
        let mut energy = 0.0f64;
        for &sample in frame {
            energy += f64::from(sample) * f64::from(sample);
        }
        let frame_rms = (energy / frame.len() as f64).sqrt() as f32;
        frame_db.push(db(frame_rms));
        frame_weight_ms.push(frame.len() as u64 * 1000 / SAMPLE_RATE as u64);
    }
    let total_ms: u64 = frame_weight_ms.iter().sum();
    let mut sorted = frame_db.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let noise_floor = percentile(&sorted, 0.10);
    let peak_frame = sorted.last().copied().unwrap_or(DB_FLOOR);
    // 整段电平都差不多时（纯音、稳态信号）第 10 百分位和信号一样高，只按
    // 「底噪 + 8 dB」会把整段当成静音；阈值再压在峰值以下 6 dB 内，保证这种
    // 情况仍算有声（判断它是不是语音本来就是模型的事）。
    let threshold = (noise_floor + VOICED_OVER_NOISE_DB)
        .min(peak_frame - 6.0)
        .max(VOICED_FLOOR_DB);
    let voiced: Vec<bool> = frame_db.iter().map(|&level| level >= threshold).collect();
    let voiced_frames = voiced.iter().filter(|&&v| v).count();
    let silence_ratio = 1.0 - voiced_frames as f32 / voiced.len() as f32;

    // 合并不超过 300 ms 的停顿，丢掉过短的段。
    let mut speech_ms: u64 = 0;
    let mut speech_segments: u32 = 0;
    let mut index = 0usize;
    while index < voiced.len() {
        if !voiced[index] {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index; // 最后一个有声帧（含）
        let mut cursor = index + 1;
        while cursor < voiced.len() {
            if voiced[cursor] {
                end = cursor;
                cursor += 1;
                continue;
            }
            // 数一下中间停了多久；停得不够久就接上。
            let mut gap = 0usize;
            while cursor < voiced.len() && !voiced[cursor] && gap <= MERGE_GAP_FRAMES {
                gap += 1;
                cursor += 1;
            }
            if cursor < voiced.len() && voiced[cursor] && gap <= MERGE_GAP_FRAMES {
                end = cursor;
                cursor += 1;
            } else {
                break;
            }
        }
        let frames = end - start + 1;
        if frames >= MIN_SEGMENT_FRAMES {
            speech_segments += 1;
            for weight in &frame_weight_ms[start..=end] {
                speech_ms += weight;
            }
        }
        index = end + 1;
    }
    let duration_ms = (len as u64) * 1000 / SAMPLE_RATE as u64;
    let speech_ratio = if total_ms == 0 {
        0.0
    } else {
        (speech_ms as f32 / total_ms as f32).min(1.0)
    };
    SpeechProfile {
        duration_ms,
        peak_dbfs: db(peak),
        rms_dbfs: db(rms),
        noise_floor_dbfs: noise_floor,
        clipping_ratio: clipped as f32 / len as f32,
        silence_ratio,
        speech_ms,
        speech_segments,
        speech_ratio,
    }
}

/// 把长音频切成模型能吃的段（每段最多 30 秒）。
///
/// 剩余长度超过 30 秒时，在 `[起点+24s, 起点+30s)` 里找能量最低的 300 ms 小窗，
/// 从窗中心切开——尽量切在自然停顿里；一样安静取靠后的位置（段更长）。
pub fn chunk_ranges(pcm: &[f32]) -> Vec<std::ops::Range<usize>> {
    let pcm_len = pcm.len();
    let mut out = Vec::new();
    if pcm_len == 0 {
        return out;
    }
    let mut start = 0usize;
    while start < pcm_len {
        let remaining = pcm_len - start;
        if remaining <= MAX_CHUNK_SAMPLES {
            out.push(start..pcm_len);
            break;
        }
        let latest_end = start + MAX_CHUNK_SAMPLES;
        let earliest = latest_end
            .saturating_sub(SPLIT_SEARCH_SAMPLES)
            .max(start + SPLIT_WINDOW_SAMPLES);
        let latest_start = latest_end.saturating_sub(SPLIT_WINDOW_SAMPLES);
        let mut best_start = earliest;
        let mut best_energy = f64::INFINITY;
        let mut candidate = earliest;
        while candidate <= latest_start {
            let mut energy = 0.0f64;
            for &sample in &pcm[candidate..candidate + SPLIT_WINDOW_SAMPLES] {
                energy += f64::from(sample) * f64::from(sample);
            }
            if energy <= best_energy {
                best_energy = energy;
                best_start = candidate;
            }
            candidate += SPLIT_STEP_SAMPLES;
        }
        let split = (best_start + SPLIT_WINDOW_SAMPLES / 2)
            .min(latest_end)
            .min(pcm_len)
            .max(start + 1);
        if split <= start {
            break;
        }
        out.push(start..split);
        start = split;
    }
    out
}

/// 把各段结果拼成一份转写：每段 trim 后非空的行用换行连接；超过
/// [`TRANSCRIPT_MAX_CHARS`] 字截断。返回 `(文本, 截断前的总字数)`；没截断时
/// 第二个是 `None`。
pub fn join_transcript(results: &[VoiceResult]) -> (String, Option<usize>) {
    let joined = results
        .iter()
        .map(|result| result.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let total = joined.chars().count();
    if total <= TRANSCRIPT_MAX_CHARS {
        return (joined, None);
    }
    let truncated: String = joined.chars().take(TRANSCRIPT_MAX_CHARS).collect();
    (truncated, Some(total))
}

fn language_display(code: &str) -> String {
    let name = match code {
        "zh" => "中文",
        "en" => "英语",
        "ja" => "日语",
        "ko" => "韩语",
        "yue" => "粤语",
        _ => return code.to_string(),
    };
    format!("{name}（{code}）")
}

fn emotion_display(code: &str) -> String {
    let name = match code {
        "NEUTRAL" => "中性",
        "HAPPY" => "高兴",
        "SAD" => "悲伤",
        "ANGRY" => "愤怒",
        "FEARFUL" => "害怕",
        "DISGUSTED" => "厌恶",
        "SURPRISED" => "惊讶",
        _ => return code.to_string(),
    };
    format!("{name}（{code}）")
}

/// 按出现顺序统计次数。
fn tally<'a>(items: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for item in items {
        if item.is_empty() {
            continue;
        }
        if let Some(entry) = out.iter_mut().find(|(name, _)| name == item) {
            entry.1 += 1;
        } else {
            out.push((item.to_string(), 1));
        }
    }
    out
}

fn tally_line(label: &str, entries: &[(String, usize)], render: fn(&str) -> String) -> String {
    if entries.is_empty() {
        return format!("- {label}：未判定");
    }
    let parts: Vec<String> = entries
        .iter()
        .map(|(name, count)| format!("{} {} 段", render(name), count))
        .collect();
    format!("- {label}：{}", parts.join("、"))
}

/// 有效字符数（去掉空白和标点），给语速估算用。
pub fn spoken_char_count(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphanumeric()).count()
}

/// 拼出给模型看的报告文本。**只摆数据，不下结论。**
#[allow(clippy::too_many_arguments)]
pub fn render_report(
    name: &str,
    info: &WavInfo,
    profile: &SpeechProfile,
    provider_label: &str,
    has_tags: bool,
    results: &[VoiceResult],
    transcribed: bool,
    transcript: &str,
    truncated_total: Option<usize>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "【音频】{name} · {} · {} · {} Hz · {} 声道\n",
        format_clock(info.duration_ms),
        info.format_label(),
        info.sample_rate,
        info.channels
    ));
    out.push_str(&format!("【识别提供方】{provider_label}\n"));

    out.push_str("【录音质量】\n");
    out.push_str(&format!(
        "- 峰值 {:.1} dBFS，整体 RMS {:.1} dBFS\n",
        profile.peak_dbfs, profile.rms_dbfs
    ));
    out.push_str(&format!(
        "- 削波采样占比 {:.2}%（|采样| ≥ 0.999 的采样 ÷ 全部采样）\n",
        profile.clipping_ratio * 100.0
    ));
    out.push_str(&format!(
        "- 底噪约 {:.1} dBFS（最安静的 10% 帧水平）\n",
        profile.noise_floor_dbfs
    ));
    out.push_str(&format!(
        "- 静音/背景占比 {:.1}%\n",
        profile.silence_ratio * 100.0
    ));
    let speech_seconds = profile.speech_ms as f64 / 1000.0;
    out.push_str(&format!(
        "- 语音活动约 {:.1} 秒，{} 段（占全段 {:.1}%）\n",
        speech_seconds,
        profile.speech_segments,
        profile.speech_ratio * 100.0
    ));
    let spoken_chars = spoken_char_count(transcript);
    if spoken_chars > 0 && profile.speech_ms > 0 {
        let per_minute =
            spoken_chars as f64 / (profile.speech_ms as f64 / 60_000.0);
        out.push_str(&format!(
            "- 语速估算约 {:.0} 字/分钟（有效字符 {} ÷ 语音活动 {:.1} 秒）\n",
            per_minute, spoken_chars, speech_seconds
        ));
    }

    out.push_str("【语音标签】\n");
    if !transcribed || results.is_empty() {
        out.push_str("- 没有识别结果，无标签。\n");
    } else if !has_tags {
        out.push_str("- 当前识别提供方不返回语种/情感/背景事件标签（只有本机 SenseVoice 插件提供）。\n");
    } else {
        let languages = tally(results.iter().map(|r| r.language.as_str()));
        let emotions = tally(results.iter().map(|r| r.emotion.as_str()));
        out.push_str(&tally_line("语种", &languages, language_display));
        out.push('\n');
        out.push_str(&tally_line("情感", &emotions, emotion_display));
        out.push('\n');
        let mut events: Vec<String> = Vec::new();
        for result in results {
            for event in &result.events {
                if !event.is_empty() && !events.contains(event) {
                    events.push(event.clone());
                }
            }
        }
        if events.is_empty() {
            out.push_str("- 背景事件：未检出（无 BGM/笑声等标记）\n");
        } else {
            out.push_str(&format!("- 背景事件：{}\n", events.join("、")));
        }
    }

    out.push_str("【转写】\n");
    if !transcribed {
        out.push_str("（未检测到语音，没有调用识别模型。）\n");
    } else if transcript.trim().is_empty() {
        out.push_str("（识别完成，但没有转写出文字；可能是噪声、音乐或语音太轻。）\n");
    } else {
        out.push_str(transcript.trim());
        out.push('\n');
        if let Some(total) = truncated_total {
            out.push_str(&format!(
                "（转写共 {total} 字，这里只给了前 {TRANSCRIPT_MAX_CHARS} 字。）\n"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::file_audio::WavEncoding;

    fn sine(amplitude: f32, ms: usize) -> Vec<f32> {
        let count = SAMPLE_RATE * ms / 1000;
        (0..count)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                (2.0 * std::f32::consts::PI * 440.0 * t).sin() * amplitude
            })
            .collect()
    }

    fn silence(ms: usize) -> Vec<f32> {
        vec![0.0; SAMPLE_RATE * ms / 1000]
    }

    #[test]
    fn analyze_finds_speech_burst_and_silence() {
        let mut pcm = silence(1000);
        pcm.extend(sine(0.5, 2000));
        pcm.extend(silence(1000));
        let profile = analyze(&pcm);
        assert_eq!(profile.duration_ms, 4000);
        assert!(profile.speech_ms >= 1800 && profile.speech_ms <= 2600, "{profile:?}");
        assert_eq!(profile.speech_segments, 1);
        assert!(profile.peak_dbfs > -7.0 && profile.peak_dbfs < -5.0, "{profile:?}");
        assert_eq!(profile.clipping_ratio, 0.0);
        assert!(profile.speech_ratio > 0.4 && profile.speech_ratio < 0.7);
        assert!(profile.silence_ratio > 0.3 && profile.silence_ratio < 0.6);
    }

    #[test]
    fn analyze_counts_clipping_and_merges_short_gaps() {
        let mut pcm = sine(1.0, 500);
        pcm.extend(silence(200)); // < 300 ms：应该并成一段
        pcm.extend(sine(1.0, 500));
        let profile = analyze(&pcm);
        assert!(profile.clipping_ratio > 0.02, "{profile:?}");
        assert_eq!(profile.speech_segments, 1);
        assert!(profile.speech_ms >= 1000, "{profile:?}");
    }

    #[test]
    fn analyze_all_silence_has_no_speech() {
        let profile = analyze(&silence(2000));
        assert_eq!(profile.speech_ms, 0);
        assert_eq!(profile.speech_segments, 0);
        assert!(profile.silence_ratio > 0.99);
    }

    #[test]
    fn chunking_cuts_at_calm_spot_within_last_six_seconds() {
        // 32 秒：26.5–27.5 秒处安静，其余都是大声正弦。
        let mut pcm = sine(0.6, 26_500);
        pcm.extend(silence(1000));
        pcm.extend(sine(0.6, 4_500));
        let ranges = chunk_ranges(&pcm);
        assert_eq!(ranges.len(), 2);
        assert!(ranges[0].end <= MAX_CHUNK_SAMPLES);
        let cut_sec = ranges[0].end as f64 / SAMPLE_RATE as f64;
        assert!(
            (26.3..=27.7).contains(&cut_sec),
            "cut at {cut_sec}s, expected inside the quiet pocket"
        );
        assert_eq!(ranges[1].end, pcm.len());
        assert!(ranges.iter().all(|r| r.end - r.start <= MAX_CHUNK_SAMPLES));
    }

    #[test]
    fn chunking_respects_limits_for_silence() {
        let pcm = vec![0.0f32; MAX_CHUNK_SAMPLES * 2 + 100];
        let ranges = chunk_ranges(&pcm);
        assert_eq!(ranges.len(), 3);
        assert!(ranges.iter().all(|r| r.end - r.start <= MAX_CHUNK_SAMPLES));
        assert_eq!(ranges.last().map(|r| r.end), Some(pcm.len()));
        assert!(chunk_ranges(&[]).is_empty());
        // 一段以内不切。
        assert_eq!(chunk_ranges(&vec![0.0f32; 1000]).len(), 1);
    }

    #[test]
    fn join_transcript_truncates_at_char_boundary() {
        let results = vec![
            VoiceResult {
                text: " 你好 ".into(),
                ..Default::default()
            },
            VoiceResult::default(),
            VoiceResult {
                text: "世界".into(),
                ..Default::default()
            },
        ];
        assert_eq!(join_transcript(&results), ("你好\n世界".to_string(), None));
        let big = vec![VoiceResult {
            text: "字".repeat(TRANSCRIPT_MAX_CHARS + 5),
            ..Default::default()
        }];
        let (text, total) = join_transcript(&big);
        assert_eq!(text.chars().count(), TRANSCRIPT_MAX_CHARS);
        assert_eq!(total, Some(TRANSCRIPT_MAX_CHARS + 5));
    }

    #[test]
    fn render_is_data_only_and_mentions_tags_and_truncation() {
        let info = WavInfo {
            encoding: WavEncoding::Pcm,
            channels: 1,
            sample_rate: 16_000,
            bits: 16,
            duration_ms: 65_400,
        };
        let profile = analyze(&{
            let mut pcm = sine(0.5, 1000);
            pcm.extend(silence(500));
            pcm
        });
        let results = vec![VoiceResult {
            text: "你好世界，这是一段测试。".into(),
            language: "zh".into(),
            emotion: "HAPPY".into(),
            events: vec!["BGM".into()],
        }];
        let report = render_report(
            "a.wav",
            &info,
            &profile,
            "本机语音插件「SenseVoice」 · 本机识别，音频不上传",
            true,
            &results,
            true,
            "你好世界，这是一段测试。",
            None,
        );
        assert!(report.contains("【音频】a.wav · 01:05.4 · WAV PCM 16 位 · 16000 Hz · 1 声道"));
        assert!(report.contains("【识别提供方】本机语音插件"));
        assert!(report.contains("【录音质量】"));
        assert!(report.contains("中文（zh） 1 段"));
        assert!(report.contains("高兴（HAPPY） 1 段"));
        assert!(report.contains("背景事件：BGM"));
        assert!(report.contains("语速估算约"));
        assert!(report.contains("【转写】\n你好世界，这是一段测试。"));
        for forbidden in ["评分", "得分", "建议", "质量很好", "质量很差", "结论"] {
            assert!(!report.contains(forbidden), "report should not contain {forbidden}");
        }

        let no_tags = render_report(
            "a.wav",
            &info,
            &profile,
            "云端语音",
            false,
            &results,
            true,
            "转写",
            None,
        );
        assert!(no_tags.contains("不返回语种/情感/背景事件标签"));

        let no_speech = render_report(
            "a.wav",
            &info,
            &profile,
            "本机语音插件",
            true,
            &[],
            false,
            "",
            None,
        );
        assert!(no_speech.contains("未检测到语音"));
        assert!(no_speech.contains("没有识别结果，无标签"));

        let empty = render_report(
            "a.wav",
            &info,
            &profile,
            "本机语音插件",
            true,
            &[VoiceResult::default()],
            true,
            "",
            None,
        );
        assert!(empty.contains("没有转写出文字"));
        // 局部变量避免未用告警
        let _ = silence(10);
    }

    #[test]
    fn spoken_chars_ignore_punctuation() {
        assert_eq!(spoken_char_count("你好，世界！hello world."), 14);
    }
}
