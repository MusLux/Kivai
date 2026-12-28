//! 云端配音提供方：包一层现有的 `media::speech`。
//!
//! 协议（OpenAI 兼容 / DashScope 原生）、请求体、音频解析和重试都不变；
//! 音色解析已经上移到 `speech::provider`，这里只负责执行。
//! `max_chars_for` / `supports_speed` 给统一解析层和工具校验用。

use super::engine::SynthAudio;
use crate::media::settings::{AsrProtocol, SpeechProfile};
use crate::media::speech::{self, SpeechRequest};
use crate::tools::ToolFailure;
use tokio_util::sync::CancellationToken;

pub fn protocol(profile: &SpeechProfile) -> AsrProtocol {
    speech::effective_protocol(profile.protocol, &profile.media.base_url)
}

pub fn max_chars_for(profile: &SpeechProfile) -> usize {
    speech::max_chars(protocol(profile))
}

pub fn supports_speed(profile: &SpeechProfile) -> bool {
    protocol(profile) != AsrProtocol::DashScope
        || speech::is_qwen_audio_tts(&profile.media.model)
}

/// 输出格式是否被迫固定 WAV：本地插件和旧的 DashScope TTS；Qwen-Audio TTS
/// 支持按请求输出 mp3/wav。
pub fn forces_wav(profile: &SpeechProfile) -> bool {
    protocol(profile) == AsrProtocol::DashScope && !speech::is_qwen_audio_tts(&profile.media.model)
}

pub async fn synthesize(
    http: &reqwest::Client,
    profile: &SpeechProfile,
    req: &SpeechRequest,
    cancel: &CancellationToken,
) -> Result<SynthAudio, ToolFailure> {
    let audio = speech::synthesize(http, &profile.media, profile.protocol, req, cancel).await?;
    Ok(SynthAudio {
        bytes: audio.bytes,
        mime: audio.mime,
        format: audio.format,
        sample_rate: 0,
        warnings: Vec::new(),
    })
}
