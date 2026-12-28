//! 本地配音引擎的公共接口。
//!
//! 插件只提供模型数据，真正的推理在宿主里实现（[`super::matcha`] /
//! [`super::moss`]）。云端提供方不经过这个 trait，直接走 `media::speech`。

use crate::media::speech::SpeechFormat;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SynthRequest {
    pub text: String,
    /// 解析过的音色 id（插件清单里的 id）。
    pub voice: String,
    /// 1.0 = 原速。`None` 按原速。
    pub speed: Option<f32>,
    /// 请求的格式；本地引擎实际总是输出 WAV。
    pub format: SpeechFormat,
}

#[derive(Clone, Debug)]
pub struct SynthAudio {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub format: SpeechFormat,
    /// 本地引擎的实际采样率；云端未知时为 0。
    pub sample_rate: u32,
    pub warnings: Vec<String>,
}

pub trait LocalTtsEngine: Send + Sync {
    fn synthesize(&self, req: &SynthRequest) -> Result<SynthAudio, String>;

    /// 引擎是否支持语速（Matcha 通过时长缩放支持）。
    fn supports_speed(&self) -> bool {
        true
    }

    /// 一次合成的等待上限（含首次载入模型）。默认 300 秒。
    fn timeout(&self) -> Duration {
        Duration::from_secs(300)
    }

    /// 空闲多久后卸载引擎释放内存；`None` = 不自动卸载。
    fn idle_ttl(&self) -> Option<Duration> {
        None
    }
}
