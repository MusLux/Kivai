//! 文件转写：把 WAV 文件喂给当前语音提供方（本地插件或云端），拼出报告。
//!
//! 深度AI 工具 `kivai_transcribe_audio` 只依赖 [`AudioFileTranscriber`]：
//! 提供方选择在 [`super::active_service`]，这里不知道「设置里选的是谁」。
//! 音频文件可以到 10 分钟，按 [`super::report::chunk_ranges`] 切成 ≤ 30 秒
//! 的段，逐段喂给同一个后端（本地每次整段重识别，云端逐段上传）。

use super::cloud::{self, CloudConfig};
use super::engine::VoiceResult;
use super::file_audio::{self, WavInfo};
use super::report::{self, SpeechProfile};
use super::VoiceManager;
use crate::deep::extension::manifest::VoiceSpec;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 解码 + 重采样的超时。200 MB 的 WAV 在本机解码通常几秒内完成。
const DECODE_TIMEOUT: Duration = Duration::from_secs(120);

/// 一个「能把 16 kHz 单声道 PCM 转成文字」的文件级后端。
///
/// 实现自己负责按 [`report::chunk_ranges`] 切段，返回和音频顺序一致的每段结果
/// （段数 = 切段数；某段没识别出内容就是空 `VoiceResult`）。
#[async_trait::async_trait]
pub trait AudioFileTranscriber: Send + Sync {
    /// 报告里「识别提供方」一行，隐私文案跟着提供方走。
    fn provider_label(&self) -> String;
    /// 后端会不会给语种/情感/事件标签。
    fn has_tags(&self) -> bool;
    /// 整段转写。返回每段一条；失败时返回给用户看的原因。
    async fn transcribe(
        &self,
        pcm: &[f32],
        cancel: &CancellationToken,
    ) -> Result<Vec<VoiceResult>, String>;
}

/// 本机语音插件（SenseVoice）。共享 [`VoiceManager`] 的引擎缓存。
pub struct LocalTranscriber {
    pub(crate) manager: VoiceManager,
    pub(crate) key: String,
    pub(crate) spec: VoiceSpec,
    pub(crate) root: PathBuf,
    pub(crate) name: String,
}

#[async_trait::async_trait]
impl AudioFileTranscriber for LocalTranscriber {
    fn provider_label(&self) -> String {
        format!("本机语音插件「{}」 · 本机识别，音频不上传", self.name)
    }

    fn has_tags(&self) -> bool {
        // 目前只有 sensevoice 引擎，句首标签会解析进 VoiceResult。
        true
    }

    async fn transcribe(
        &self,
        pcm: &[f32],
        cancel: &CancellationToken,
    ) -> Result<Vec<VoiceResult>, String> {
        let ranges = report::chunk_ranges(pcm);
        let total = ranges.len();
        let mut results = Vec::with_capacity(total);
        for (index, range) in ranges.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err("转写已取消。".into());
            }
            let samples = pcm[range].to_vec();
            let manager = self.manager.clone();
            let key = self.key.clone();
            let spec = self.spec.clone();
            let root = self.root.clone();
            let joined =
                tokio::task::spawn_blocking(move || manager.transcribe(&key, &spec, &root, &samples))
                    .await;
            match joined {
                Ok(Ok(result)) => results.push(result),
                Ok(Err(error)) => {
                    return Err(format!(
                        "第 {} 段（共 {total} 段）识别失败：{error}",
                        index + 1
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "第 {} 段（共 {total} 段）的识别线程异常退出：{error}",
                        index + 1
                    ));
                }
            }
        }
        Ok(results)
    }
}

/// 云端语音模型（文件式）。实时模型只支持话筒，这里直接拒绝并说明怎么换。
pub struct CloudTranscriber {
    pub(crate) config: CloudConfig,
}

#[async_trait::async_trait]
impl AudioFileTranscriber for CloudTranscriber {
    fn provider_label(&self) -> String {
        let detail = self.config.detail();
        if crate::provider::is_local_base(&self.config.base_url) {
            format!("云端语音 · {detail} · 本机服务，音频不发到外网")
        } else {
            format!("云端语音 · {detail} · 音频会上传到该接入点")
        }
    }

    fn has_tags(&self) -> bool {
        false
    }

    async fn transcribe(
        &self,
        pcm: &[f32],
        cancel: &CancellationToken,
    ) -> Result<Vec<VoiceResult>, String> {
        if cloud::supports_live_stream(&self.config.model) {
            return Err(format!(
                "当前的云端语音模型「{}」是实时模型，只支持话筒输入，不能转写音频文件；\
                 到「设置 → 模型 → 语音识别模型」换一个文件式语音模型，或者用本机语音插件。",
                self.config.model
            ));
        }
        let ranges = report::chunk_ranges(pcm);
        let total = ranges.len();
        let mut results = Vec::with_capacity(total);
        for (index, range) in ranges.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err("转写已取消。".into());
            }
            match cloud::transcribe(&self.config, &pcm[range]).await {
                Ok(text) => results.push(VoiceResult {
                    text,
                    ..Default::default()
                }),
                Err(error) => {
                    return Err(format!(
                        "第 {} 段（共 {total} 段）云端识别失败：{error}",
                        index + 1
                    ));
                }
            }
        }
        Ok(results)
    }
}

/// 一次文件转写的完整结果（报告文本 + 给界面/测试用的客观数据）。
pub struct TranscribeOutcome {
    #[allow(dead_code)] // 测试核对客观分析；工具层只拿 report
    pub info: WavInfo,
    #[allow(dead_code)] // 测试核对客观分析；工具层只拿 report
    pub profile: SpeechProfile,
    pub report: String,
}

/// 转写一段 WAV 文件字节：解码 → 客观分析 → 有语音才调模型 → 拼报告。
///
/// 没检测到语音时不调用识别模型（省时间、省云端费用），报告里也写明。
pub async fn transcribe_wav_bytes(
    service: Arc<dyn AudioFileTranscriber>,
    name: &str,
    bytes: Vec<u8>,
    cancel: CancellationToken,
) -> Result<TranscribeOutcome, String> {
    let decode = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let decoded = file_audio::decode_wav(&bytes)?;
        let pcm = super::audio::to_target_rate(&decoded.samples, decoded.info.sample_rate);
        Ok((decoded.info, pcm))
    });
    let decoded = tokio::select! {
        _ = cancel.cancelled() => return Err("转写已取消。".into()),
        result = tokio::time::timeout(DECODE_TIMEOUT, decode) => match result {
            Ok(Ok(Ok(value))) => value,
            Ok(Ok(Err(error))) => return Err(error),
            Ok(Err(error)) => return Err(format!("解码音频时线程异常退出：{error}")),
            Err(_) => return Err("解码音频超时（文件太大或格式有问题）。".into()),
        },
    };
    let (info, pcm) = decoded;

    // 分析本身很快（10 分钟音频也就几十毫秒），直接算，不折腾线程。
    let profile = report::analyze(&pcm);

    let provider_label = service.provider_label();
    let has_tags = service.has_tags();
    let (transcribed, results) = if profile.speech_ms == 0 {
        (false, Vec::<VoiceResult>::new())
    } else {
        let results = service.transcribe(&pcm, &cancel).await?;
        (true, results)
    };
    let (transcript, truncated_total) = report::join_transcript(&results);
    let report_text = report::render_report(
        name,
        &info,
        &profile,
        &provider_label,
        has_tags,
        &results,
        transcribed,
        &transcript,
        truncated_total,
    );
    Ok(TranscribeOutcome {
        info,
        profile,
        report: report_text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::file_audio::WavEncoding;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 假后端：每段返回固定标签，记下调用次数。
    struct FakeService {
        calls: AtomicUsize,
        chunks_seen: AtomicUsize,
        tags: bool,
    }

    #[async_trait::async_trait]
    impl AudioFileTranscriber for FakeService {
        fn provider_label(&self) -> String {
            "测试提供方".into()
        }
        fn has_tags(&self) -> bool {
            self.tags
        }
        async fn transcribe(
            &self,
            pcm: &[f32],
            _cancel: &CancellationToken,
        ) -> Result<Vec<VoiceResult>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let ranges = report::chunk_ranges(pcm);
            self.chunks_seen.store(ranges.len(), Ordering::SeqCst);
            Ok(ranges
                .iter()
                .enumerate()
                .map(|(i, _)| VoiceResult {
                    text: format!("第{}段文字", i + 1),
                    language: "zh".into(),
                    emotion: "NEUTRAL".into(),
                    events: vec![],
                })
                .collect())
        }
    }

    fn wav_16k(samples: &[i16]) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&32000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[tokio::test]
    async fn silence_skips_the_model_and_says_so() {
        let service = Arc::new(FakeService {
            calls: AtomicUsize::new(0),
            chunks_seen: AtomicUsize::new(0),
            tags: true,
        });
        let bytes = wav_16k(&vec![0i16; 16_000]);
        let outcome = transcribe_wav_bytes(
            service.clone(),
            "quiet.wav",
            bytes,
            CancellationToken::new(),
        )
        .await
        .expect("transcribe");
        assert_eq!(service.calls.load(Ordering::SeqCst), 0);
        assert!(outcome.report.contains("未检测到语音"));
        assert_eq!(outcome.info.encoding, WavEncoding::Pcm);
        assert_eq!(outcome.profile.speech_segments, 0);
    }

    #[tokio::test]
    async fn speech_is_transcribed_with_report() {
        let service = Arc::new(FakeService {
            calls: AtomicUsize::new(0),
            chunks_seen: AtomicUsize::new(0),
            tags: false,
        });
        // 2 秒 0.4 幅度正弦（16 kHz / 1 kHz，周期正好 16 采样）。
        let samples: Vec<i16> = (0..32_000)
            .map(|i| (((i % 16) as f32 / 16.0 * std::f32::consts::TAU).sin() * 0.4 * 32767.0) as i16)
            .collect();
        let outcome = transcribe_wav_bytes(
            service.clone(),
            "talk.wav",
            wav_16k(&samples),
            CancellationToken::new(),
        )
        .await
        .expect("transcribe");
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.chunks_seen.load(Ordering::SeqCst), 1);
        assert!(outcome.report.contains("第1段文字"));
        assert!(outcome.report.contains("测试提供方"));
        assert!(outcome.report.contains("不返回语种/情感/背景事件标签"));
    }

    #[tokio::test]
    async fn cancelled_transcription_stops() {
        let service = Arc::new(FakeService {
            calls: AtomicUsize::new(0),
            chunks_seen: AtomicUsize::new(0),
            tags: true,
        });
        let cancel = CancellationToken::new();
        cancel.cancel();
        let samples: Vec<i16> = (0..16_000)
            .map(|i| (((i % 16) as f32 / 16.0 * std::f32::consts::TAU).sin() * 0.4 * 32767.0) as i16)
            .collect();
        let err = transcribe_wav_bytes(service.clone(), "talk.wav", wav_16k(&samples), cancel)
            .await
            .err()
            .expect("should cancel");
        assert!(err.contains("取消"), "{err}");
    }
}
