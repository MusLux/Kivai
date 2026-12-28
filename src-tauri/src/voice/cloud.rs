//! 云端语音：把整段录音发给服务商做转写。
//!
//! ## 边界
//!
//! - 云端是**宿主级提供方**，不是扩展插件：不走 `voice.input` 授权，也不受
//!   深度AI 总开关影响。它的可用性只取决于「AI模型页里配没配语音模型」。
//! - 录音仍然只在内存里；停止录音后把整段 16 kHz 单声道 PCM 编成 WAV，发一次
//!   请求。**不做实时预览**：文件式接口没有「边录边传」，重复上传整段音频既慢
//!   又贵（2026-11-08 用户拍板）。
//! - 这里只做协议适配，不碰推理。`voice/engine.rs` 那套本地模型加载不适用于
//!   云端，两者在上层按 `Local / Cloud` 分叉。
//! - Key 只在内存里出现，不落库、不进日志；错误信息只带服务商响应体的截断，
//!   不带请求头。
//!
//! ## 两种协议
//!
//! 「OpenAI 兼容」只是事实标准，不是每家都实现。2026-11-08 实测：阿里云百炼的
//! `/compatible-mode/v1` 下面**没有** `/audio/transcriptions`（路由直接 404），
//! 它的语音模型只认自家的 `multimodal-generation` 原生接口。所以语音配置多了一个
//! 协议项（[`AsrProtocol`]）：`Auto` 按接入点域名选，用户也能显式指定。

use crate::domain::EndpointKind;
use crate::media::settings::{self, AsrProtocol, MediaRole, ResolveError};
use serde::Deserialize;
use std::time::Duration;

/// 解析好的云端语音配置。**明文 Key 只活在这里**。
#[derive(Clone, Debug)]
pub struct CloudConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub endpoint_label: String,
    pub endpoint_kind: EndpointKind,
    pub asr_protocol: AsrProtocol,
}

impl CloudConfig {
    /// 详情面板里的一行：「接入点名 · 模型」。
    pub fn detail(&self) -> String {
        format!("{} · {}", self.endpoint_label, self.model)
    }
}

/// 云端提供方的可用性。`config = None` 时 `reason` 一定有内容。
pub struct CloudAvailability {
    pub config: Option<CloudConfig>,
    pub reason: String,
}

impl CloudAvailability {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            config: None,
            reason: reason.into(),
        }
    }
}

/// 读 AI模型页里那一对「语音接入点 + 模型」，并判断它能不能用。
///
/// 判据全部来自 [`settings::resolve_detailed`]，这里只多一条「云端接入点必须
/// 有 Key」——媒体工具允许空 Key（本机服务），语音的云端接入点不允许。
pub fn availability(conn: &rusqlite::Connection) -> CloudAvailability {
    match settings::resolve_detailed(conn, MediaRole::Audio) {
        Ok(resolved)
            if !crate::provider::is_local_base(&resolved.base_url)
                && resolved.api_key.trim().is_empty() =>
        {
            CloudAvailability::unavailable("接入点还没有填 API Key")
        }
        Ok(resolved) => {
            let config = CloudConfig {
                base_url: resolved.base_url,
                api_key: resolved.api_key,
                model: resolved.model,
                endpoint_label: resolved.endpoint_label,
                endpoint_kind: resolved.endpoint_kind,
                asr_protocol: resolved.asr_protocol,
            };
            // 实时模型只走 WebSocket，别让它走到批量接口去拿一个没有文字的
            // 成功响应。目前只接了 qwen3-asr 这一支的会话制协议；fun-asr-realtime
            // / paraformer-realtime 用的是另一套任务制协议（run-task），不能混用。
            if is_realtime_model(&config.model) && !supports_live_stream(&config.model) {
                return CloudAvailability::unavailable(format!(
                    "{} 用的是另一套实时（WebSocket）协议，还没接入；\
                     要边说边出字请选 qwen3-asr-flash-realtime，或改用文件式语音模型。",
                    config.model
                ));
            }
            if supports_live_stream(&config.model)
                && protocol_for(&config) != AsrProtocol::DashScope
            {
                return CloudAvailability::unavailable(format!(
                    "{} 是实时（WebSocket）模型，目前只接 DashScope 原生协议的实时接口；\
                     这个接入点请改选文件式语音模型。",
                    config.model
                ));
            }
            CloudAvailability {
                config: Some(config),
                reason: String::new(),
            }
        }
        Err(ResolveError::NotConfigured) => {
            CloudAvailability::unavailable("未配置云端语音模型。")
        }
        Err(error) => CloudAvailability::unavailable(error.reason()),
    }
}

/// 停止录音后调用一次。`pcm` 必须已经是 16 kHz 单声道。
pub async fn transcribe(config: &CloudConfig, pcm: &[f32]) -> std::result::Result<String, String> {
    match protocol_for(config) {
        AsrProtocol::DashScope => dashscope(config, pcm).await,
        _ => openai_compatible(config, pcm).await,
    }
}

/// 这次到底走哪种协议。`Auto` 只看主机名，不看路径：用户填
/// `/compatible-mode/v1` 还是裸域名，都应该认成阿里云（百炼和 Qwen Token Plan
/// 的 `*.qianwenaiapi.com` 都算）。
fn protocol_for(config: &CloudConfig) -> AsrProtocol {
    match config.asr_protocol {
        AsrProtocol::Auto => {
            if is_dashscope_host(&config.base_url) {
                AsrProtocol::DashScope
            } else {
                AsrProtocol::OpenAi
            }
        }
        explicit => explicit,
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

/// 实时（WebSocket 流式）语音模型。它们不提供「一次上传整段音频」的 HTTP
/// 接口。
pub(crate) fn is_realtime_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("realtime")
}

/// 能接进 [`super::realtime`] 的那一类实时模型。
///
/// 名字里带 realtime 不等于同一套协议：`qwen3-asr-flash-realtime` 走会话制
/// `/api-ws/v1/realtime`（session.update / input_audio_buffer.* / session.finish），
/// 而 `fun-asr-realtime`、`paraformer-realtime` 走任务制 `/api-ws/v1/inference`
/// （run-task / finish-task，事件名完全不同）。只认前者。
pub(crate) fn supports_live_stream(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.starts_with("qwen") && is_realtime_model(&model)
}

/// `scheme://host[:port]`，去掉路径。`None` = 地址里没有主机名。
pub(crate) fn authority(base_url: &str) -> Option<&str> {
    let rest = base_url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        None
    } else {
        Some(authority)
    }
}

fn host_of(base_url: &str) -> Option<&str> {
    let authority = authority(base_url)?;
    // 去掉可能存在的 userinfo 和端口。
    let host = authority.rsplit('@').next().unwrap_or(authority);
    Some(host.split(':').next().unwrap_or(host))
}

// ─────────────────────────── OpenAI 兼容 ───────────────────────────

/// 把 16 kHz 单声道 f32 采样编成 16-bit PCM WAV（纯内存，44 字节头 + 数据）。
pub fn wav(pcm: &[f32], sample_rate: u32) -> Vec<u8> {
    const CHANNELS: u16 = 1;
    const BITS: u16 = 16;
    let block_align = CHANNELS * BITS / 8;
    let byte_rate = sample_rate * block_align as u32;
    let data_len = (pcm.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);

    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt 块长度
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&BITS.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());

    for sample in pcm {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// 测试按钮用的内置短语音：16 kHz 单声道 16-bit WAV，说的是「你好，语音测试。」。
///
/// 以前测试拿 1 秒纯静音走链路；Qwen Token Plan 的 qwen-audio-asr 会把这种
/// 无效音频直接回 400（有时连原因都不给，只有 `{}`），配置明明正确也测不过。
/// 换成一小小段真实人声走完全相同的 `transcribe` 链路，顺便还能看到识别结果。
pub fn test_pcm() -> Vec<f32> {
    const WAV: &[u8] = include_bytes!("assets/asr-test.wav");
    let mut offset = 12;
    let mut data: &[u8] = &[];
    while offset + 8 <= WAV.len() {
        let id = &WAV[offset..offset + 4];
        let size = u32::from_le_bytes([
            WAV[offset + 4],
            WAV[offset + 5],
            WAV[offset + 6],
            WAV[offset + 7],
        ]) as usize;
        let body = offset + 8;
        let end = (body + size).min(WAV.len());
        if id == b"data" {
            data = &WAV[body..end];
            break;
        }
        offset = body + size + (size & 1);
    }
    data.chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / i16::MAX as f32)
        .collect()
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    /// 有的兼容服务在没听清时给 `null`。
    text: Option<String>,
}

async fn openai_compatible(
    config: &CloudConfig,
    pcm: &[f32],
) -> std::result::Result<String, String> {
    let url = crate::provider::v1_path(&config.base_url, "audio/transcriptions");
    let body = wav(pcm, crate::voice::audio::TARGET_RATE);

    let response = send_with_retry(|| {
        let part = reqwest::multipart::Part::bytes(body.clone())
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| format!("构造语音请求失败：{e}"))?;
        let form = reqwest::multipart::Form::new()
            .text("model", config.model.clone())
            .part("file", part);
        Ok(with_auth(client().post(&url).multipart(form), &config.api_key))
    })
    .await?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| format!("读取语音服务响应失败：{e}{}", source_chain(&e)))?;

    if !status.is_success() {
        // 404/405 基本只有一种解释：这个接入点根本没有 OpenAI 的语音转写路由。
        // 把「返回 404」翻译成用户能动作的一句话，比让他在模型名上猜半天有用。
        if matches!(status.as_u16(), 404 | 405) {
            return Err(format!(
                "这个接入点没有 OpenAI 兼容的语音转写接口（{url} 返回 {status}）。\
                 如果它是阿里云百炼，把「接口协议」改成 DashScope 原生再试。"
            ));
        }
        return Err(format!("语音服务返回 {status}：{}", snippet(&text, 300)));
    }

    let parsed: TranscriptionResponse = serde_json::from_str(&text).map_err(|_| {
        format!(
            "语音服务返回了看不懂的内容（期望 {{\"text\": \"…\"}}）：{}",
            snippet(&text, 200)
        )
    })?;
    Ok(parsed.text.unwrap_or_default())
}

// ─────────────────────────── DashScope 原生 ───────────────────────────

/// DashScope 的语音/多模态生成接口。语音模型（fun-asr 等）只认这一条。
const DASHSCOPE_NATIVE_PATH: &str = "/api/v1/services/aigc/multimodal-generation/generation";

/// 原生接口的地址：保留接入点的主机，换成原生路径。
///
/// 用户填的是 `https://dashscope.aliyuncs.com/compatible-mode/v1`，拼接时只能
/// 取 `scheme://主机`；直接往后面接路径会得到 `/compatible-mode/v1/api/...`。
fn dashscope_url(base_url: &str) -> std::result::Result<String, String> {
    let (scheme, _) = base_url
        .split_once("://")
        .ok_or_else(|| format!("语音接入点地址看不懂（缺少 http:// 或 https://）：{base_url}"))?;
    let authority = authority(base_url).ok_or_else(|| {
        format!("语音接入点地址里没有主机名：{base_url}")
    })?;
    Ok(format!("{scheme}://{authority}{DASHSCOPE_NATIVE_PATH}"))
}

/// 有的模型要求显式给 `parameters.format` / `sample_rate`：
/// fun-asr、paraformer、qwen-audio-3.x-asr 系列都是必填，不给会回
/// `400 format is empty（UNSUPPORTED_FORMAT）`；qwen3-asr 系没有这一项，
/// 多传反而可能被拒。按模型名分一次叉，别给两家塞同一份参数。
fn needs_native_parameters(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("fun-asr") || model.contains("paraformer") || model.contains("qwen-audio")
}

#[derive(Deserialize)]
struct NativeResponse {
    output: Option<NativeOutput>,
    /// Token Plan 的 qwen-audio-3.x 实测把识别结果放在顶层 `text` / `sentence`，
    /// 没有 `output` 包裹；官方文档的示例则是 `output.text`，两种都认。
    text: Option<String>,
    sentence: Option<NativeSentence>,
    code: Option<String>,
    message: Option<String>,
}

impl NativeResponse {
    fn into_text(self) -> String {
        let output_text = self.output.map(NativeOutput::into_text).unwrap_or_default();
        if !output_text.trim().is_empty() {
            return output_text.trim().to_string();
        }
        if let Some(text) = self
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return text.to_string();
        }
        self.sentence
            .and_then(|sentence| sentence.text)
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

/// 原生接口不止一种返回形状，按模型分：
///
/// - fun-asr / paraformer：整段文字直接在 `output.text`；
/// - qwen3-asr-flash：文字在 `output.choices[].message.content`，`content`
///   可能是字符串，也可能是 `[{ "text": … }]`；
/// - 句子级接口还会给 `output.sentence` / `output.sentences`。
///
/// 2026-11-08 用户实测「识别完了输入框没写入」：就是 qwen3-asr-flash 这种
/// 形状被当成空字符串直接丢掉了——请求其实成功，只是我们只认 `output.text`。
#[derive(Deserialize, Default)]
struct NativeOutput {
    text: Option<String>,
    choices: Option<Vec<NativeChoice>>,
    sentence: Option<NativeSentence>,
    sentences: Option<Vec<NativeSentence>>,
}

#[derive(Deserialize)]
struct NativeChoice {
    message: Option<NativeChoiceMessage>,
}

#[derive(Deserialize)]
struct NativeChoiceMessage {
    content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct NativeSentence {
    text: Option<String>,
}

impl NativeOutput {
    fn into_text(self) -> String {
        if let Some(text) = self.text.as_deref() {
            let text = text.trim();
            if !text.is_empty() {
                return text.to_string();
            }
        }

        let mut choices_text = String::new();
        for choice in self.choices.unwrap_or_default() {
            let Some(content) = choice.message.and_then(|message| message.content) else {
                continue;
            };
            match content {
                serde_json::Value::String(text) => choices_text.push_str(&text),
                serde_json::Value::Array(items) => {
                    for item in items {
                        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                            choices_text.push_str(text);
                        }
                    }
                }
                _ => {}
            }
        }
        let choices_text = choices_text.trim();
        if !choices_text.is_empty() {
            return choices_text.to_string();
        }

        let mut sentences_text = String::new();
        for sentence in self
            .sentences
            .unwrap_or_default()
            .into_iter()
            .chain(self.sentence)
        {
            if let Some(text) = sentence.text {
                sentences_text.push_str(&text);
            }
        }
        sentences_text.trim().to_string()
    }
}

async fn dashscope(config: &CloudConfig, pcm: &[f32]) -> std::result::Result<String, String> {
    let url = dashscope_url(&config.base_url)?;
    // 原生接口只收公网 URL 或 base64 data URI，收不了 multipart 文件。
    let audio = base64(&wav(pcm, crate::voice::audio::TARGET_RATE));
    let mut body = serde_json::json!({
        "model": config.model,
        "input": {
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "input_audio",
                    "input_audio": { "data": format!("data:audio/wav;base64,{audio}") }
                }]
            }]
        }
    });
    if needs_native_parameters(&config.model) {
        body["parameters"] = serde_json::json!({
            "format": "wav",
            "sample_rate": "16000"
        });
    }

    let response = send_with_retry(|| {
        Ok(with_auth(
            client()
                .post(&url)
                // 非流式要显式关掉 SSE；qwen-audio-asr 在 Token Plan 网关上
                // 实测可用的请求就带这个头。
                .header("X-DashScope-SSE", "disable")
                .json(&body),
            &config.api_key,
        ))
    })
    .await?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| format!("读取语音服务响应失败：{e}{}", source_chain(&e)))?;

    let parsed: NativeResponse = serde_json::from_str(&text)
        .map_err(|_| format!("语音服务返回了看不懂的内容：{}", snippet(&text, 300)))?;

    // 静音或没说话时，ASR 会回 400 + ASR_RESPONSE_HAVE_NO_WORDS，而不是空文本。
    // 这不是故障，按「没识别出文字」处理；否则用户只是没出声，界面却报错。
    if no_words(&parsed) {
        return Ok(String::new());
    }

    if !status.is_success() {
        let body = snippet(&text, 300);
        let detail = native_error(&parsed).unwrap_or_else(|| {
            // 有的网关（Token Plan 实测）出错只回空对象 `{}`，不给任何原因；
            // 把请求地址带上，至少能看出打到了哪个接口。
            if body.is_empty() || body == "{}" {
                format!("服务端没有给出原因（{url}）")
            } else {
                body
            }
        });
        return Err(format!("语音服务返回 {status}：{detail}"));
    }
    // DashScope 的错误也可能带着 200 返回（SSE 之外的接口偶尔这样），
    // 有 message 就按失败处理，别把空字符串当成「没听清」。
    if let Some(detail) = native_error(&parsed) {
        return Err(format!("语音服务返回错误：{detail}"));
    }
    Ok(parsed.into_text())
}

/// 静音 / 没说话：服务端明确说「这段音频里没有词」。
///
/// 码可能落在 `code`，也可能被放进 `message`（阿里云不同接口不一致），两边都认。
fn no_words(parsed: &NativeResponse) -> bool {
    [parsed.message.as_deref(), parsed.code.as_deref()]
        .into_iter()
        .flatten()
        .any(|text| text.to_ascii_uppercase().contains("ASR_RESPONSE_HAVE_NO_WORDS"))
}

/// DashScope 的错误体是 `{code, message, request_id}`。个别失败只带 `code`
/// 不给 `message`，这种情况也要当成错误，不能落进「空文本」那条路。
fn native_error(parsed: &NativeResponse) -> Option<String> {
    let message = parsed
        .message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let code = parsed
        .code
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    match (message, code) {
        (Some(message), Some(code)) => Some(format!("{message}（{code}）")),
        (Some(message), None) => Some(message.to_string()),
        (None, Some(code)) => Some(code.to_string()),
        (None, None) => None,
    }
}

/// 标准 base64。只为发请求编一次音频，不引新依赖。
pub(crate) fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | b2 as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

// ─────────────────────────── 公共 ───────────────────────────

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        // 云端通常几秒；本机 whisper.cpp 在 CPU 上可能更慢。用户点停止后会
        // 看到「正在识别…」，不要 30 秒就掐断。
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap_or_default()
}

/// 连接层偶发被重置（Windows 上常见 `os error 10054`，或 TLS 握手被打断）
/// 时重试一次。请求还没拿到响应，重试是安全的；**超时不重试**，否则用户
/// 要白等两轮 120 秒。服务端明确返回的 4xx/5xx 不经过这里，不会被重试。
async fn send_with_retry(
    build: impl Fn() -> std::result::Result<reqwest::RequestBuilder, String>,
) -> std::result::Result<reqwest::Response, String> {
    match build()?.send().await {
        Ok(response) => Ok(response),
        Err(error) if !error.is_timeout() => {
            tokio::time::sleep(Duration::from_millis(400)).await;
            build()?.send().await.map_err(|error| {
                format!("连接语音服务失败：{error}{}", source_chain(&error))
            })
        }
        Err(error) => Err(format!(
            "连接语音服务失败：{error}{}",
            source_chain(&error)
        )),
    }
}

fn with_auth(
    request: reqwest::RequestBuilder,
    api_key: &str,
) -> reqwest::RequestBuilder {
    if api_key.trim().is_empty() {
        request
    } else {
        request.bearer_auth(api_key.trim())
    }
}

/// 把 reqwest 错误背后的真实原因串出来。
///
/// `reqwest::Error` 的 Display 只有一句「error sending request for url」，
/// 真正的原因（证书、DNS、连接被重置）在 `source()` 里。2026-11-08 用户只看到
/// 前半句，根本没法判断是不是网络问题——这半句就是给那一刻用的。
fn source_chain(error: &reqwest::Error) -> String {
    use std::error::Error;
    let mut out = String::new();
    let mut current = error.source();
    while let Some(source) = current {
        out.push_str("（");
        out.push_str(&source.to_string());
        out.push('）');
        current = source.source();
    }
    out
}

/// 错误里只放一小段响应体，避免把整页 HTML 或超长 JSON 塞进横幅。
fn snippet(text: &str, limit: usize) -> String {
    let mut out: String = text.trim().chars().take(limit).collect();
    if text.trim().chars().count() > limit {
        out.push('…');
    }
    out
}

/// 给状态构建用：把解析好的配置换成提供方键的一部分。
/// 接入点、模型或协议一换，键就变，缓存/状态自然失效。
pub fn provider_key(config: &CloudConfig) -> String {
    format!(
        "cloud-{}-{}-{:?}",
        config.endpoint_label, config.model, config.asr_protocol
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_is_16k_mono_16bit() {
        let bytes = wav(&[0.0, 0.5, -0.5], 16_000);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 1); // PCM
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1); // 单声道
        assert_eq!(
            u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
            16_000
        );
        assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16); // 位深
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]),
            6
        );
        assert_eq!(bytes.len(), 44 + 6);
        // 0.5 四舍五入到 i16 的 16383（f32 乘 i16::MAX 后截断）。
        let second = i16::from_le_bytes([bytes[46], bytes[47]]);
        assert!(second > 16_000);
    }

    #[test]
    fn transcriptions_url_keeps_the_v1_prefix() {
        assert_eq!(
            crate::provider::v1_path("https://api.openai.com/v1", "audio/transcriptions"),
            "https://api.openai.com/v1/audio/transcriptions"
        );
    }

    #[test]
    fn auto_picks_dashscope_only_for_aliyun_hosts() {
        let config = |base_url: &str| CloudConfig {
            base_url: base_url.into(),
            api_key: String::new(),
            model: "m".into(),
            endpoint_label: "ep".into(),
            endpoint_kind: EndpointKind::Cloud,
            asr_protocol: AsrProtocol::Auto,
        };
        assert_eq!(
            protocol_for(&config("https://dashscope.aliyuncs.com/compatible-mode/v1")),
            AsrProtocol::DashScope
        );
        assert_eq!(
            protocol_for(&config("https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1")),
            AsrProtocol::DashScope
        );
        assert_eq!(
            protocol_for(&config("https://api.siliconflow.cn/v1")),
            AsrProtocol::OpenAi
        );
        // 显式选择优先，哪怕域名不像阿里云。
        let mut explicit = config("https://api.siliconflow.cn/v1");
        explicit.asr_protocol = AsrProtocol::DashScope;
        assert_eq!(protocol_for(&explicit), AsrProtocol::DashScope);
    }

    /// 静音会被服务端当成「没有词」报错，界面要按空结果处理。
    #[test]
    fn no_words_errors_are_empty_results() {
        let parsed: NativeResponse = serde_json::from_str(
            r#"{"code":"CLIENT_ERROR","message":"ASR_RESPONSE_HAVE_NO_WORDS"}"#,
        )
        .unwrap();
        assert!(no_words(&parsed));
        let other: NativeResponse =
            serde_json::from_str(r#"{"code":"InvalidApiKey","message":"bad"}"#).unwrap();
        assert!(!no_words(&other));
    }

    #[test]
    fn native_parameters_cover_every_model_that_requires_format() {
        assert!(needs_native_parameters("fun-asr-flash"));
        assert!(needs_native_parameters("paraformer-realtime-v2"));
        assert!(needs_native_parameters("qwen-audio-3.0-asr-flash"));
        assert!(needs_native_parameters("Qwen-Audio-3.0-ASR-Flash"));
        assert!(!needs_native_parameters("qwen3-asr-flash"));
    }

    #[test]
    fn native_url_keeps_the_host_and_drops_the_compatible_prefix() {
        assert_eq!(
            dashscope_url("https://dashscope.aliyuncs.com/compatible-mode/v1").unwrap(),
            "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert_eq!(
            dashscope_url("https://ws-1.cn-beijing.maas.aliyuncs.com/v1").unwrap(),
            "https://ws-1.cn-beijing.maas.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert!(dashscope_url("dashscope.aliyuncs.com/v1").is_err());
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0, 255, 128]), "AP+A");
    }

    #[test]
    fn native_body_text_is_read_and_errors_are_kept() {
        let ok = r#"{"output":{"text":"你好","sentence":{}},"usage":{"duration":2}}"#;
        let parsed: NativeResponse = serde_json::from_str(ok).unwrap();
        assert_eq!(parsed.into_text(), "你好");
        // Token Plan 实测回来的形状：没有 output 包裹，文本在顶层。
        let top = r#"{"text":"你好，语音测试。","sentence":{"text":"你好，语音测试。"}}"#;
        let parsed: NativeResponse = serde_json::from_str(top).unwrap();
        assert_eq!(parsed.into_text(), "你好，语音测试。");
        let bad = r#"{"code":"InvalidApiKey","message":"Invalid API-key provided."}"#;
        let parsed: NativeResponse = serde_json::from_str(bad).unwrap();
        assert_eq!(
            native_error(&parsed).unwrap(),
            "Invalid API-key provided.（InvalidApiKey）"
        );
    }

    /// 测试按钮的内置音频必须真的是人声，不能退回成静音。
    #[test]
    fn builtin_test_audio_is_speech_not_silence() {
        let pcm = test_pcm();
        assert_eq!(pcm.len(), 42_400); // 「你好，语音测试。」约 2.65 秒 @16 kHz
        let peak = pcm.iter().fold(0.0f32, |max, sample| max.max(sample.abs()));
        assert!(peak > 0.05, "峰值只有 {peak}，内置测试音频像是静音");
    }

    #[test]
    fn realtime_models_are_not_batch_transcribable() {
        assert!(is_realtime_model("qwen3-asr-flash-realtime"));
        assert!(is_realtime_model("Qwen3-ASR-Flash-Realtime"));
        assert!(!is_realtime_model("qwen3-asr-flash"));
        assert!(!is_realtime_model("fun-asr-flash"));
        // 同为实时模型，只有 qwen 那一支能用会话制协议接进来。
        assert!(supports_live_stream("qwen3-asr-flash-realtime"));
        assert!(supports_live_stream("Qwen3-ASR-Flash-Realtime"));
        assert!(!supports_live_stream("fun-asr-realtime"));
        assert!(!supports_live_stream("paraformer-realtime"));
        assert!(!supports_live_stream("qwen3-asr-flash"));
        // 只有 code、没有 message 的失败也要报出来。
        let parsed: NativeResponse =
            serde_json::from_str(r#"{"code":"UnsupportedModel"}"#).unwrap();
        assert_eq!(native_error(&parsed).unwrap(), "UnsupportedModel");
    }

    /// qwen3-asr-flash 把文字放在 `output.choices[].message.content`，
    /// 字符串和 `[{ "text": … }]` 两种都要认。
    #[test]
    fn native_text_reads_qwen3_asr_choices() {
        let qwen = r#"{"output":{"choices":[{"finish_reason":"stop","message":
            {"role":"assistant","content":[{"text":"今天天气不错"}]}}]},"request_id":"x"}"#;
        let parsed: NativeResponse = serde_json::from_str(qwen).unwrap();
        assert_eq!(
            parsed.output.map(NativeOutput::into_text).unwrap_or_default(),
            "今天天气不错"
        );

        let compat = r#"{"output":{"choices":[{"message":{"content":"直接是字符串"}}]}}"#;
        let parsed: NativeResponse = serde_json::from_str(compat).unwrap();
        assert_eq!(
            parsed.output.map(NativeOutput::into_text).unwrap_or_default(),
            "直接是字符串"
        );

        // 句子级形状兜底。
        let sentences = r#"{"output":{"sentences":[{"text":"第一句。"},{"text":"第二句。"}]}}"#;
        let parsed: NativeResponse = serde_json::from_str(sentences).unwrap();
        assert_eq!(
            parsed.output.map(NativeOutput::into_text).unwrap_or_default(),
            "第一句。第二句。"
        );
    }
}
