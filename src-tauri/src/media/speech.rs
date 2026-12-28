//! 配音（TTS）。
//!
//! 两种协议，按设置里的协议项分：
//!
//! - **OpenAI 兼容**：`POST {base}/v1/audio/speech`，请求体是 JSON，响应体是
//!   音频二进制（多数服务商给 mp3/wav）。
//! - **DashScope 原生**：按模型家族分两条接口，都返回 `output.audio.url` 的临时
//!   音频链接（约 24 小时有效），单次最多 600 字。
//!   - 旧的 Qwen3-TTS（qwen3-tts-flash 等）：
//!     `POST {host}/api/v1/services/aigc/multimodal-generation/generation`，固定
//!     返回 WAV，不支持语速。
//!   - Qwen-Audio TTS（qwen-audio-3.0-tts-plus 等）：
//!     `POST {host}/api/v1/services/audio/tts/SpeechSynthesizer`，请求里带
//!     `input.format`（mp3/wav）和 `input.rate`（语速 0.5–2.0）。
//!   百炼的兼容模式**没有** `/audio/speech`（2026-11-24 用户实测 404；Token Plan
//!   的兼容模式对未知路由回 HTTP 400 `url error`）。
//!
//! 协议差异只扩展这个文件，工具层和设置层不用知道细节。
//!
//! 两条硬约束：
//!
//! 1. **音频字节永远不进工具结果**。它只落盘，工具只回路径；`tool_replay`
//!    只有文本通道，把 base64 塞进去既会截断也会撑爆上下文。
//! 2. **音色清单约束的是模型在单次调用里传的 voice**。清单非空时，模型传的
//!    voice 必须能对上 voice 参数或名字；对不上就把截断后的清单返回给模型，
//!    让它重选，而不是把一个猜出来的名字发给服务商。用户亲手填的当前音色
//!    不受这条约束——界面允许直接输入清单外的 voice 参数，由服务商校验。

use crate::media::settings::{AsrProtocol, ResolvedMedia};
use crate::provider::{api_error, ensure_success, http_err, v1_path};
use crate::tools::ToolFailure;
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// OpenAI 兼容接口单次合成的文本上限。超过就报错让模型分段，Kivai 不自动拼接。
pub const MAX_SPEECH_CHARS: usize = 2000;
/// DashScope 原生配音接口单次最多 600 字（服务商硬限制）。
pub const DASHSCOPE_MAX_SPEECH_CHARS: usize = 600;
pub const MIN_SPEED: f32 = 0.25;
pub const MAX_SPEED: f32 = 4.0;

const DASHSCOPE_NATIVE_PATH: &str = "/api/v1/services/aigc/multimodal-generation/generation";
const QWEN_AUDIO_TTS_PATH: &str = "/api/v1/services/audio/tts/SpeechSynthesizer";
const MAX_SPEECH_BYTES: u64 = 64 * 1024 * 1024;
const SYNTH_TIMEOUT_SECS: u64 = 180;
/// Qwen-Audio TTS 的 `input.rate` 硬范围。
pub const QWEN_AUDIO_MIN_SPEED: f32 = 0.5;
pub const QWEN_AUDIO_MAX_SPEED: f32 = 2.0;

/// 这次到底走哪种协议。`Auto` 只看主机名，不看路径：用户填
/// `/compatible-mode/v1` 还是裸域名，都应该认成阿里云（百炼和 Qwen Token Plan
/// 都算；Token Plan 的新域名是 `*.qianwenaiapi.com`，原生接口在同一台主机上）。
///
/// 判据只在这里写一次：请求分支、字数上限、工具校验都调它。
pub fn effective_protocol(configured: AsrProtocol, base_url: &str) -> AsrProtocol {
    match configured {
        AsrProtocol::Auto => {
            if is_dashscope_host(base_url) {
                AsrProtocol::DashScope
            } else {
                AsrProtocol::OpenAi
            }
        }
        explicit => explicit,
    }
}

/// 协议对应的单次文本上限。`Auto` 自己不该走到这里（先过
/// [`effective_protocol`]），真走到了按宽松的 OpenAI 兼容算。
pub fn max_chars(protocol: AsrProtocol) -> usize {
    match protocol {
        AsrProtocol::DashScope => DASHSCOPE_MAX_SPEECH_CHARS,
        _ => MAX_SPEECH_CHARS,
    }
}

fn is_dashscope_host(base_url: &str) -> bool {
    let Some(host) = host_of(base_url) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "aliyuncs.com"
        || host.ends_with(".aliyuncs.com")
        || host == "qianwenaiapi.com"
        || host.ends_with(".qianwenaiapi.com")
}

/// 新的 Qwen-Audio TTS 家族（qwen-audio-3.0-tts-plus、qwen-audio-3.1-tts-flash
/// 等）不走旧的 `multimodal-generation`，而是专用的语音合成接口。只看模型名，
/// 不看主机：同一模型在百炼和 Token Plan 上走同一条路径。
pub fn is_qwen_audio_tts(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("qwen-audio-") && model.contains("tts")
}

/// `scheme://host[:port]` 里的主机名，去掉 userinfo 和端口。
fn host_of(base_url: &str) -> Option<&str> {
    let rest = base_url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    // IPv6 字面量不在考虑范围内；接入点地址都是域名。
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() { None } else { Some(host) }
}

/// 原生接口的地址：保留接入点的主机，换成原生路径。
///
/// 用户填的是 `https://dashscope.aliyuncs.com/compatible-mode/v1`，拼接时只能
/// 取 `scheme://主机`；直接往后面接路径会得到 `/compatible-mode/v1/api/...`。
fn native_url(base_url: &str, path: &str) -> Result<String, String> {
    let (scheme, _) = base_url
        .split_once("://")
        .ok_or_else(|| format!("配音接入点地址看不懂（缺少 http:// 或 https://）：{base_url}"))?;
    let rest = base_url.split_once("://").map(|(_, r)| r).unwrap_or("");
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        return Err(format!("配音接入点地址里没有主机名：{base_url}"));
    }
    Ok(format!("{scheme}://{authority}{path}"))
}

/// 旧 Qwen3-TTS 的 DashScope 原生地址。
pub fn dashscope_url(base_url: &str) -> Result<String, String> {
    native_url(base_url, DASHSCOPE_NATIVE_PATH)
}

/// Qwen-Audio TTS 的专用语音合成地址。
pub fn qwen_audio_tts_url(base_url: &str) -> Result<String, String> {
    native_url(base_url, QWEN_AUDIO_TTS_PATH)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeechFormat {
    Mp3,
    Wav,
}

impl SpeechFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mp3" => Some(Self::Mp3),
            "wav" => Some(Self::Wav),
            _ => None,
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
        }
    }

    pub fn extension(self) -> &'static str {
        self.wire()
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Wav => "audio/wav",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::Wav => "WAV",
        }
    }
}

#[derive(Debug)]
pub struct SpeechRequest {
    pub text: String,
    /// 已经解析成 voice 参数的值（解析在 `speech::provider` 里做）。
    pub voice: String,
    pub format: SpeechFormat,
    /// `None` = 用户没指定，不发 `speed` 字段（有些兼容实现不认它）。
    pub speed: Option<f32>,
}

#[derive(Debug)]
pub struct SpeechAudio {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub format: SpeechFormat,
}

/// 校验文本并按协议给出上限。返回 trim 后的文本。
fn checked_text<'a>(raw: &'a str, limit: usize) -> Result<&'a str, ToolFailure> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(ToolFailure::failed("要合成的文本是空的。"));
    }
    let chars = text.chars().count();
    if chars > limit {
        return Err(ToolFailure::failed(format!(
            "文本有 {chars} 字，超过单次 {limit} 字的上限。请分成多段分别调用，每次不超过 {limit} 字；Kivai 不会自动拼接。"
        )));
    }
    Ok(text)
}

/// 拼 OpenAI 兼容 `/audio/speech` 的请求体。纯函数，字段写错时服务商只会给一个
/// 没上下文的 400，所以这里能拦的全拦。
pub fn speech_body(model: &str, req: &SpeechRequest) -> Result<Value, ToolFailure> {
    let text = checked_text(&req.text, MAX_SPEECH_CHARS)?;
    if req.voice.trim().is_empty() {
        return Err(ToolFailure::failed("没有可用的音色。"));
    }
    if let Some(speed) = req.speed {
        validate_speed(speed)?;
    }

    let mut body = json!({
        "model": model,
        "input": text,
        "voice": req.voice.trim(),
        "response_format": req.format.wire(),
    });
    if let Some(speed) = req.speed {
        // 1.2f32 as f64 会变成 1.2000000476837158，别把浮点噪声发给服务商。
        let rounded = (f64::from(speed) * 1000.0).round() / 1000.0;
        if let Some(n) = serde_json::Number::from_f64(rounded) {
            body["speed"] = Value::Number(n);
        }
    }
    Ok(body)
}

/// 拼 Qwen-Audio TTS（`/api/v1/services/audio/tts/SpeechSynthesizer`）的请求体。
///
/// 官方格式支持 mp3/pcm/wav/opus，这里只发 mp3/wav；语速字段是 `input.rate`
/// （0.5–2.0），和采样率 `sample_rate` 不是一回事。采样率不传，用服务商默认值。
pub fn qwen_audio_tts_body(model: &str, req: &SpeechRequest) -> Result<Value, ToolFailure> {
    let text = checked_text(&req.text, DASHSCOPE_MAX_SPEECH_CHARS)?;
    if req.voice.trim().is_empty() {
        return Err(ToolFailure::failed("没有可用的音色。"));
    }
    let mut input = json!({
        "text": text,
        "voice": req.voice.trim(),
        "format": req.format.wire(),
    });
    if let Some(speed) = req.speed {
        if !speed.is_finite() || !(QWEN_AUDIO_MIN_SPEED..=QWEN_AUDIO_MAX_SPEED).contains(&speed) {
            return Err(ToolFailure::failed(format!(
                "Qwen-Audio 配音的语速必须在 {QWEN_AUDIO_MIN_SPEED}–{QWEN_AUDIO_MAX_SPEED} 之间，现在是 {speed}。"
            )));
        }
        let rounded = (f64::from(speed) * 1000.0).round() / 1000.0;
        if let Some(n) = serde_json::Number::from_f64(rounded) {
            input["rate"] = Value::Number(n);
        }
    }
    Ok(json!({
        "model": model,
        "input": input,
    }))
}

/// 拼 DashScope 原生配音请求体（旧 Qwen3-TTS）。
///
/// 原生接口不认 `response_format` / `speed`：固定回 WAV、没有语速参数。传了语速
/// 就明确报错，而不是悄悄丢掉——用户以为调了 1.5 倍速、听到的却是原速，更难查。
pub fn dashscope_body(model: &str, req: &SpeechRequest) -> Result<Value, ToolFailure> {
    let text = checked_text(&req.text, DASHSCOPE_MAX_SPEECH_CHARS)?;
    if req.voice.trim().is_empty() {
        return Err(ToolFailure::failed("没有可用的音色。"));
    }
    if req.speed.is_some() {
        return Err(ToolFailure::failed(
            "百炼原生配音接口不支持语速（speed），请去掉 speed 再调用。",
        ));
    }
    Ok(json!({
        "model": model,
        "input": {
            "text": text,
            "voice": req.voice.trim(),
            "language_type": "Auto",
        },
    }))
}

fn validate_speed(speed: f32) -> Result<(), ToolFailure> {
    if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return Err(ToolFailure::failed(format!(
            "语速必须在 {MIN_SPEED}–{MAX_SPEED} 之间，现在是 {speed}。"
        )));
    }
    Ok(())
}

/// 从 Content-Type 判断实际音频格式。泛型/缺失时回退到请求的格式。
pub fn format_from_content_type(
    content_type: Option<&str>,
    requested: SpeechFormat,
) -> Result<SpeechFormat, ToolFailure> {
    let Some(raw) = content_type else {
        return Ok(requested);
    };
    let mime = raw
        .split(';')
        .next()
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty() || mime == "application/octet-stream" || mime == "binary/octet-stream" {
        return Ok(requested);
    }
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" | "audio/mpeg3" => Ok(SpeechFormat::Mp3),
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Ok(SpeechFormat::Wav),
        other if other.starts_with("audio/") => Err(ToolFailure::failed(format!(
            "配音服务返回了不支持的音频格式「{other}」，第一版只保存 mp3/wav。"
        ))),
        // 有些服务商会回 application/force-download 之类；按请求的格式存。
        _ => Ok(requested),
    }
}

/// 解析响应体。**200 也可能是 JSON 错误体**——不识别的话会把一段 JSON 存成
/// `.mp3`，用户点开就是一个坏文件。
pub fn parse_audio_body(
    content_type: Option<&str>,
    bytes: Vec<u8>,
    requested: SpeechFormat,
) -> Result<SpeechAudio, ToolFailure> {
    if bytes.is_empty() {
        return Err(ToolFailure::failed("配音服务返回了空响应。"));
    }
    if bytes.len() as u64 > MAX_SPEECH_BYTES {
        return Err(ToolFailure::failed(format!(
            "配音音频有 {}，超过上限 {}。",
            crate::tools::human_size(bytes.len() as u64),
            crate::tools::human_size(MAX_SPEECH_BYTES)
        )));
    }

    let looks_json = content_type
        .map(|c| c.to_ascii_lowercase().contains("json"))
        .unwrap_or(false)
        || bytes
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| *b == b'{' || *b == b'[');
    if looks_json {
        let message = serde_json::from_slice::<Value>(&bytes)
            .map(|v| json_error_message(&v))
            .unwrap_or_else(|_| "服务商返回了无法解析的 JSON".to_string());
        return Err(ToolFailure::failed(format!("配音服务返回了错误：{message}")));
    }

    let format = format_from_content_type(content_type, requested)?;
    let mime = content_type
        .map(|c| c.split(';').next().unwrap_or(c).trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| format.mime().to_string());
    Ok(SpeechAudio {
        bytes,
        mime,
        format,
    })
}

fn json_error_message(v: &Value) -> String {
    v.pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| v.get("message").and_then(Value::as_str))
        .or_else(|| v.get("error").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| v.to_string().chars().take(300).collect())
}

/// 从 DashScope 原生响应里取音频地址。成功形状：
/// `{"output":{"audio":{"url":"https://…wav"}}}`。
///
/// 失败也见过 200 + `{"code":…,"message":…}` 的情况，`api_error` 能认出来。
pub fn dashscope_audio_url(v: &Value) -> Result<String, ToolFailure> {
    if let Some(url) = v
        .pointer("/output/audio/url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(url.to_string());
    }
    let detail = api_error(v).unwrap_or_else(|| v.to_string().chars().take(300).collect());
    Err(ToolFailure::failed(format!(
        "配音服务没有返回音频地址：{detail}"
    )))
}

/// OpenAI 兼容：请求体直接换回音频字节。
async fn openai_compatible(
    http: &reqwest::Client,
    media: &ResolvedMedia,
    req: &SpeechRequest,
) -> Result<SpeechAudio, ToolFailure> {
    let body = speech_body(&media.model, req)?;
    let url = v1_path(&media.base_url, "audio/speech");

    let resp = super::provider::auth(http.post(&url), &media.api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| ToolFailure::failed(http_err(e, "生成配音", &url).to_string()))?;
    let status = resp.status();
    let resp = ensure_success(resp, &url, "生成配音")
        .await
        .map_err(|e| {
            let mut message = e.to_string();
            // 百炼/Token Plan 的兼容模式没有 /audio/speech：有的回 404，有的回
            // 400 `url error`；都提示换原生协议。
            let lower = message.to_ascii_lowercase();
            if status.as_u16() == 404
                || status.as_u16() == 405
                || (status.as_u16() == 400 && lower.contains("url error"))
            {
                message.push_str(
                    "\n这个接入点可能没有 OpenAI 兼容的 `/v1/audio/speech` 接口。\
                     百炼 / Token Plan 的 TTS 模型请把「接口协议」改成 DashScope 原生（或自动）。",
                );
            }
            ToolFailure::failed(message)
        })?;

    if let Some(len) = resp.content_length()
        && len > MAX_SPEECH_BYTES
    {
        return Err(ToolFailure::failed(format!(
            "配音音频有 {}，超过上限 {}。",
            crate::tools::human_size(len),
            crate::tools::human_size(MAX_SPEECH_BYTES)
        )));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ToolFailure::failed(format!("读取配音音频失败：{e}")))?;
    parse_audio_body(content_type.as_deref(), bytes.to_vec(), req.format)
}

/// DashScope 原生：按模型家族选接口拼请求，先拿 JSON 里的临时地址，再下载音频。
async fn dashscope(
    http: &reqwest::Client,
    media: &ResolvedMedia,
    req: &SpeechRequest,
) -> Result<SpeechAudio, ToolFailure> {
    let qwen_audio = is_qwen_audio_tts(&media.model);
    let (body, url, fallback_format) = if qwen_audio {
        (
            qwen_audio_tts_body(&media.model, req)?,
            qwen_audio_tts_url(&media.base_url).map_err(ToolFailure::failed)?,
            req.format,
        )
    } else {
        (
            dashscope_body(&media.model, req)?,
            dashscope_url(&media.base_url).map_err(ToolFailure::failed)?,
            SpeechFormat::Wav,
        )
    };

    let resp = super::provider::auth(http.post(&url), &media.api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| ToolFailure::failed(http_err(e, "生成配音", &url).to_string()))?;
    let status = resp.status();
    let resp = ensure_success(resp, &url, "生成配音")
        .await
        .map_err(|e| {
            let mut message = e.to_string();
            if status.as_u16() == 404 || status.as_u16() == 405 {
                message.push_str("\n这个接入点可能没有 DashScope 原生配音接口。");
            }
            // 百炼这边最常见的 400：voice 不是官方 id。把常见音色直接列出来，
            // 免得用户对着「Invalid voice」去猜地址、模型或 Key。
            if status.as_u16() == 400
                && message.to_ascii_lowercase().contains("invalid voice")
            {
                if qwen_audio {
                    message.push_str(
                        "\nQwen-Audio 配音的 voice 要用官方音色 id（区分大小写，且要和模型版本匹配），\
                         比如 qwen-audio-3.0-tts-plus 的 longanhuan_v3.6；清单里的名字或自造的值都不算。",
                    );
                } else {
                    message.push_str(
                        "\n百炼的 voice 要用官方音色 id（区分大小写），比如 qwen3-tts-flash 的 \
                         Cherry / Serena / Ethan / Chelsie；清单里的名字或自造的值都不算。",
                    );
                }
            }
            ToolFailure::failed(message)
        })?;
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolFailure::failed(format!("配音服务返回的不是合法 JSON：{e}")))?;
    let audio_url = dashscope_audio_url(&v)?;
    download_audio(http, &audio_url, fallback_format).await
}

/// 下载 DashScope 给的临时音频地址。地址来自服务商返回值，必须过抓网页同一道
/// 公网闸，否则一个「音频地址」就能让 Kivai 去摸内网。
async fn download_audio(
    http: &reqwest::Client,
    raw: &str,
    fallback_format: SpeechFormat,
) -> Result<SpeechAudio, ToolFailure> {
    let url = crate::web::guard::check_url(raw)
        .await
        .map_err(|e| ToolFailure::failed(format!("配音地址不能用：{e}")))?;
    let resp = http
        .get(url.clone())
        .send()
        .await
        .map_err(|e| ToolFailure::failed(http_err(e, "下载配音", url.as_str()).to_string()))?;
    let resp = ensure_success(resp, url.as_str(), "下载配音")
        .await
        .map_err(|e| ToolFailure::failed(e.to_string()))?;

    if let Some(len) = resp.content_length()
        && len > MAX_SPEECH_BYTES
    {
        return Err(ToolFailure::failed(format!(
            "配音音频有 {}，超过上限 {}。",
            crate::tools::human_size(len),
            crate::tools::human_size(MAX_SPEECH_BYTES)
        )));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ToolFailure::failed(format!("读取配音音频失败：{e}")))?;
    // Content-Type 缺失时才用回退格式：旧接口固定 WAV，Qwen-Audio TTS 按请求的格式。
    parse_audio_body(content_type.as_deref(), bytes.to_vec(), fallback_format)
}

/// 发一次真实合成请求。超时/取消都走 `tokio::select!`，和视频下载一致。
pub async fn synthesize(
    http: &reqwest::Client,
    media: &ResolvedMedia,
    protocol: AsrProtocol,
    req: &SpeechRequest,
    cancel: &CancellationToken,
) -> Result<SpeechAudio, ToolFailure> {
    let protocol = effective_protocol(protocol, &media.base_url);
    let call = async {
        match protocol {
            AsrProtocol::DashScope => dashscope(http, media, req).await,
            _ => openai_compatible(http, media, req).await,
        }
    };

    tokio::select! {
        _ = cancel.cancelled() => Err(ToolFailure::failed("已中断。")),
        r = tokio::time::timeout(std::time::Duration::from_secs(SYNTH_TIMEOUT_SECS), call) => match r {
            Ok(v) => v,
            Err(_) => Err(ToolFailure::failed(format!(
                "生成配音超过 {SYNTH_TIMEOUT_SECS} 秒没有回应，已放弃。"
            ))),
        },
    }
}

/// 原子落盘：先写 `.part`，成功再 rename；失败/取消清理半截文件。
pub async fn save_atomic(
    path: &Path,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<u64, ToolFailure> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "speech.mp3".to_string());
    let temp = path.with_file_name(format!("{file_name}.part"));
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| ToolFailure::failed(format!("建不了配音目录：{e}")))?;
    }

    let write = async {
        tokio::fs::write(&temp, bytes)
            .await
            .map_err(|e| ToolFailure::failed(format!("写不了配音文件：{e}")))?;
        tokio::fs::rename(&temp, path)
            .await
            .map_err(|e| ToolFailure::failed(format!("保存配音失败：{e}")))
    };

    match tokio::select! {
        _ = cancel.cancelled() => Err(ToolFailure::failed("已中断。")),
        r = write => r,
    } {
        Ok(()) => Ok(bytes.len() as u64),
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp).await;
            let _ = tokio::fs::remove_file(path).await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> SpeechRequest {
        SpeechRequest {
            text: text.into(),
            voice: "voice-1".into(),
            format: SpeechFormat::Mp3,
            speed: None,
        }
    }

    #[test]
    fn speech_body_has_the_openai_fields() {
        let mut req = request("你好");
        req.speed = Some(1.2);
        let body = speech_body("tts-1", &req).unwrap();
        assert_eq!(body["model"], "tts-1");
        assert_eq!(body["input"], "你好");
        assert_eq!(body["voice"], "voice-1");
        assert_eq!(body["response_format"], "mp3");
        assert_eq!(body["speed"], 1.2);

        // 没显式传语速就不发 speed，兼容不认这个字段的服务商。
        let body = speech_body("tts-1", &request("你好")).unwrap();
        assert!(body.get("speed").is_none());
    }

    #[test]
    fn speech_body_rejects_empty_and_too_long_text_and_bad_speed() {
        assert!(speech_body("tts-1", &request("   ")).is_err());

        let ok = "字".repeat(MAX_SPEECH_CHARS);
        assert!(speech_body("tts-1", &request(&ok)).is_ok());
        let too_long = "字".repeat(MAX_SPEECH_CHARS + 1);
        let err = speech_body("tts-1", &request(&too_long)).unwrap_err();
        assert!(err.to_string().contains("上限"));

        let mut req = request("你好");
        req.speed = Some(0.1);
        assert!(speech_body("tts-1", &req).is_err());
        req.speed = Some(MAX_SPEED);
        assert!(speech_body("tts-1", &req).is_ok());
        req.speed = Some(f32::NAN);
        assert!(speech_body("tts-1", &req).is_err());
    }

    #[test]
    fn content_type_decides_the_saved_extension() {
        assert_eq!(
            format_from_content_type(Some("audio/wav; charset=binary"), SpeechFormat::Mp3)
                .unwrap(),
            SpeechFormat::Wav
        );
        assert_eq!(
            format_from_content_type(Some("audio/mpeg"), SpeechFormat::Wav).unwrap(),
            SpeechFormat::Mp3
        );
        assert_eq!(
            format_from_content_type(Some("application/octet-stream"), SpeechFormat::Mp3)
                .unwrap(),
            SpeechFormat::Mp3
        );
        assert!(format_from_content_type(Some("audio/ogg"), SpeechFormat::Mp3).is_err());
    }

    #[test]
    fn json_error_bodies_are_not_saved_as_audio() {
        let body = br#"{"error":{"message":"model not found"}}"#.to_vec();
        let err = parse_audio_body(Some("application/json"), body, SpeechFormat::Mp3)
            .unwrap_err();
        assert!(err.to_string().contains("model not found"));

        // 有些服务商给 200 + JSON 但 Content-Type 是 octet-stream。
        let body = br#"{"message":"quota exceeded"}"#.to_vec();
        let err = parse_audio_body(
            Some("application/octet-stream"),
            body,
            SpeechFormat::Mp3,
        )
        .unwrap_err();
        assert!(err.to_string().contains("quota exceeded"));

        assert!(
            parse_audio_body(None, Vec::new(), SpeechFormat::Mp3).is_err()
        );
    }

    #[test]
    fn binary_bodies_keep_the_reported_mime() {
        let audio = parse_audio_body(
            Some("audio/mpeg"),
            vec![0xFF, 0xFB, 0x90],
            SpeechFormat::Mp3,
        )
        .unwrap();
        assert_eq!(audio.mime, "audio/mpeg");
        assert_eq!(audio.format, SpeechFormat::Mp3);
        assert_eq!(audio.bytes.len(), 3);
    }

    #[test]
    fn auto_protocol_uses_the_endpoint_host() {
        assert_eq!(
            effective_protocol(
                AsrProtocol::Auto,
                "https://dashscope.aliyuncs.com/compatible-mode/v1"
            ),
            AsrProtocol::DashScope
        );
        assert_eq!(
            effective_protocol(
                AsrProtocol::Auto,
                "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1"
            ),
            AsrProtocol::DashScope
        );
        assert_eq!(
            effective_protocol(
                AsrProtocol::Auto,
                "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"
            ),
            AsrProtocol::DashScope
        );
        assert_eq!(
            effective_protocol(AsrProtocol::Auto, "https://api.siliconflow.cn/v1"),
            AsrProtocol::OpenAi
        );
        // 显式选择优先，哪怕域名不像阿里云。
        assert_eq!(
            effective_protocol(AsrProtocol::OpenAi, "https://dashscope.aliyuncs.com/v1"),
            AsrProtocol::OpenAi
        );
        assert_eq!(max_chars(AsrProtocol::DashScope), 600);
        assert_eq!(max_chars(AsrProtocol::OpenAi), MAX_SPEECH_CHARS);
    }

    #[test]
    fn dashscope_url_replaces_the_compatible_path() {
        assert_eq!(
            dashscope_url("https://dashscope.aliyuncs.com/compatible-mode/v1").unwrap(),
            "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert_eq!(
            dashscope_url("https://dashscope.aliyuncs.com").unwrap(),
            "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert!(dashscope_url("dashscope.aliyuncs.com/v1").is_err());
    }

    #[test]
    fn qwen_audio_tts_url_uses_the_speech_synthesizer_path_on_the_same_host() {
        assert_eq!(
            qwen_audio_tts_url("https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1")
                .unwrap(),
            "https://token-plan.maas.qianwenaiapi.com/api/v1/services/audio/tts/SpeechSynthesizer"
        );
        assert_eq!(
            qwen_audio_tts_url("https://dashscope.aliyuncs.com/compatible-mode/v1").unwrap(),
            "https://dashscope.aliyuncs.com/api/v1/services/audio/tts/SpeechSynthesizer"
        );
    }

    #[test]
    fn qwen_audio_tts_models_are_recognized_by_name() {
        assert!(is_qwen_audio_tts("qwen-audio-3.0-tts-plus"));
        assert!(is_qwen_audio_tts("qwen-audio-3.1-tts-flash"));
        assert!(!is_qwen_audio_tts("qwen3-tts-flash"));
        assert!(!is_qwen_audio_tts("qwen-audio-asr"));
    }

    #[test]
    fn qwen_audio_tts_body_has_the_synthesizer_shape_and_limits() {
        let mut req = request("你好");
        req.format = SpeechFormat::Wav;
        let body = qwen_audio_tts_body("qwen-audio-3.0-tts-plus", &req).unwrap();
        assert_eq!(body["model"], "qwen-audio-3.0-tts-plus");
        assert_eq!(body["input"]["text"], "你好");
        assert_eq!(body["input"]["voice"], "voice-1");
        assert_eq!(body["input"]["format"], "wav");
        assert!(body["input"].get("rate").is_none());
        assert!(body["input"].get("language_type").is_none());

        let mut req = request("你好");
        req.speed = Some(1.3);
        let body = qwen_audio_tts_body("qwen-audio-3.0-tts-plus", &req).unwrap();
        assert_eq!(body["input"]["format"], "mp3");
        assert_eq!(body["input"]["rate"], 1.3);

        let mut req = request("你好");
        req.speed = Some(0.3);
        let err = qwen_audio_tts_body("qwen-audio-3.0-tts-plus", &req).unwrap_err();
        assert!(err.message().contains("0.5"), "{err}");
        req.speed = Some(2.5);
        assert!(qwen_audio_tts_body("qwen-audio-3.0-tts-plus", &req).is_err());

        let too_long = "字".repeat(DASHSCOPE_MAX_SPEECH_CHARS + 1);
        let err =
            qwen_audio_tts_body("qwen-audio-3.0-tts-plus", &request(&too_long)).unwrap_err();
        assert!(err.message().contains("600"), "{err}");
    }

    #[test]
    fn dashscope_body_has_the_native_shape_and_limits() {
        let body = dashscope_body("qwen3-tts-flash", &request("你好")).unwrap();
        assert_eq!(body["model"], "qwen3-tts-flash");
        assert_eq!(body["input"]["text"], "你好");
        assert_eq!(body["input"]["voice"], "voice-1");
        assert_eq!(body["input"]["language_type"], "Auto");
        assert!(body.get("response_format").is_none());

        let ok = "字".repeat(DASHSCOPE_MAX_SPEECH_CHARS);
        assert!(dashscope_body("qwen3-tts-flash", &request(&ok)).is_ok());
        let too_long = "字".repeat(DASHSCOPE_MAX_SPEECH_CHARS + 1);
        let err = dashscope_body("qwen3-tts-flash", &request(&too_long)).unwrap_err();
        assert!(err.message().contains("600"), "{err}");

        let mut req = request("你好");
        req.speed = Some(1.5);
        let err = dashscope_body("qwen3-tts-flash", &req).unwrap_err();
        assert!(err.message().contains("不支持语速"), "{err}");
    }

    #[test]
    fn dashscope_audio_url_is_extracted_and_errors_are_kept() {
        let url = dashscope_audio_url(&json!({
            "output": { "audio": { "url": "https://dashscope-result.oss-cn-beijing.aliyuncs.com/a.wav" } }
        }))
        .unwrap();
        assert!(url.ends_with("/a.wav"));

        let err = dashscope_audio_url(&json!({
            "code": "Throttling",
            "message": "Requests rate limit exceeded"
        }))
        .unwrap_err();
        assert!(err.message().contains("Requests rate limit exceeded"), "{err}");

        assert!(dashscope_audio_url(&json!({ "output": {} })).is_err());
    }
}
