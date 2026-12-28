//! 云端文字识别：把图片交给一个支持看图的对话模型转写。
//!
//! ## 边界
//!
//! - 云端是**宿主级提供方**，不是扩展插件：不走 `ocr.text` 授权，也不受
//!   深度AI 总开关影响。可用性只取决于「AI模型页里配没配文字识别模型」。
//! - 用的是现有的 OpenAI 兼容 `/chat/completions`：模型必须支持图片输入
//!   （Qwen-VL、GLM-4V 这一类）。不另存 Key，复用接入点里已有的那一把。
//! - 本机识别包可用时默认优先本机；云端是第二个提供方。图片在发请求前压到
//!   [`MAX_EDGE`] 长边、JPEG 编码，base64 后作为 data URL 发出，**不再落盘**。
//! - 这里只做协议适配；`PageOcr` 是同步接口，调用方都在 `spawn_blocking` 里
//!   （文档解析、读图工具、设置页测试），所以用一条临时 current-thread
//!   Runtime 把异步请求跑完，不把同步接口改成异步。

use crate::domain::EndpointKind;
use crate::document::PageOcr;
use crate::media::settings::{self, MediaRole, ResolveError};
use base64::Engine;
use image::{DynamicImage, GenericImageView};
use serde::Deserialize;
use serde_json::Value;
use std::io::Cursor;
use std::time::Duration;

/// 云端识别的输入长边。再大通常也不会多看出细节，base64 却会成倍变长。
const MAX_EDGE: u32 = 2048;
/// JPEG 质量。文字扫描件用高质量，避免压缩边缘把笔画糊掉。
const JPEG_QUALITY: u8 = 90;
/// 单次请求的超时。正常视觉模型几秒到几十秒；超过这个数就不再等。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// 固定的转写提示。只要求「逐字转写」，不让模型总结、翻译或补全。
const SYSTEM_PROMPT: &str = "你是文字识别（OCR）引擎。把图片里所有可见文字逐字转写成纯文本，\
按阅读顺序排列。只输出图片中的文字，不要解释、总结、翻译、补全或说明；\
保留原语言和大小写、段落与换行；表格按行输出，单元格用制表符分隔；\
看不清的字用「□」代替，不要猜测；不要 Markdown 代码块或其他标记。";

const USER_PROMPT: &str = "识别这张图片里的所有文字。";

/// 解析好的云端文字识别配置。**明文 Key 只活在这里**。
#[derive(Clone, Debug)]
pub struct CloudConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub endpoint_label: String,
    pub endpoint_kind: EndpointKind,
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

/// 读 AI模型页里那一对「文字识别接入点 + 模型」，并判断它能不能用。
///
/// 判据全部来自 [`settings::resolve_detailed`]，这里只多一条「非本机接入点
/// 必须有 Key」。和语音云端一样：本机服务允许空 Key。
pub fn availability(conn: &rusqlite::Connection) -> CloudAvailability {
    match settings::resolve_detailed(conn, MediaRole::Ocr) {
        Ok(resolved)
            if !crate::provider::is_local_base(&resolved.base_url)
                && resolved.api_key.trim().is_empty() =>
        {
            CloudAvailability::unavailable("接入点还没有填 API Key")
        }
        Ok(resolved) => CloudAvailability {
            config: Some(CloudConfig {
                base_url: resolved.base_url,
                api_key: resolved.api_key,
                model: resolved.model,
                endpoint_label: resolved.endpoint_label,
                endpoint_kind: resolved.endpoint_kind,
            }),
            reason: String::new(),
        },
        Err(ResolveError::NotConfigured) => {
            CloudAvailability::unavailable("未配置云端视觉模型。")
        }
        Err(error) => CloudAvailability::unavailable(error.reason()),
    }
}

/// 一个云端识别提供方的运行期句柄。配置很小，不需要像本地 ONNX 那样缓存。
pub struct CloudOcr {
    config: CloudConfig,
}

impl CloudOcr {
    pub fn new(config: CloudConfig) -> Self {
        Self { config }
    }
}

impl PageOcr for CloudOcr {
    fn recognize(&self, image: &DynamicImage) -> Result<String, String> {
        // `PageOcr` 是同步的；调用方都在 blocking 线程里。这里现开一条
        // current-thread Runtime 跑 reqwest，避免把整份文档解析改成异步。
        let data_url = encode_image(image)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("启动云端识别失败：{e}"))?;
        runtime.block_on(transcribe(&self.config, &data_url))
    }
}

/// 把图片压到 [`MAX_EDGE`] 长边以内并编成 JPEG data URL。
fn encode_image(image: &DynamicImage) -> Result<String, String> {
    let (width, height) = image.dimensions();
    let resized;
    let source = if width.max(height) > MAX_EDGE {
        resized = image.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Lanczos3);
        &resized
    } else {
        image
    };
    let rgb = source.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode_image(&rgb)
        .map_err(|e| format!("把图片编码成 JPEG 失败：{e}"))?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(out.into_inner())
    ))
}

async fn transcribe(config: &CloudConfig, data_url: &str) -> Result<String, String> {
    let url = crate::provider::v1_path(&config.base_url, "chat/completions");
    let body = serde_json::json!({
        "model": config.model,
        "messages": [
            { "role": "system", "content": SYSTEM_PROMPT },
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": USER_PROMPT },
                    { "type": "image_url", "image_url": { "url": data_url } }
                ]
            }
        ]
    });

    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("创建云端识别请求失败：{e}"))?;
    let response = send_with_retry(&client, &url, &config.api_key, &body).await?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| format!("读取文字识别服务响应失败：{e}{}", source_chain(&e)))?;

    let parsed: ChatResponse = serde_json::from_str(&text).map_err(|_| {
        format!(
            "文字识别服务返回了看不懂的内容（期望 chat/completions 的 JSON）：{}",
            snippet(&text, 300)
        )
    })?;

    if let Some(detail) = parsed.error.as_ref().and_then(ApiError::message) {
        return Err(format!("文字识别服务返回错误：{detail}"));
    }
    if !status.is_success() {
        if matches!(status.as_u16(), 404 | 405) {
            return Err(format!(
                "这个接入点没有 OpenAI 兼容的对话接口（{url} 返回 {status}）。\
                 云端文字识别需要一个支持图片输入的对话模型，确认接入点地址和模型后再试。"
            ));
        }
        let mut message = format!("文字识别服务返回 {status}：{}", snippet(&text, 300));
        if looks_like_vision_rejection(&text) {
            message.push_str("；这个模型可能不支持图片输入，换一个视觉模型再试。");
        }
        return Err(message);
    }

    let choice = parsed
        .choices
        .as_deref()
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            format!(
                "文字识别服务没有返回任何结果：{}",
                snippet(&text, 300)
            )
        })?;
    let content = choice
        .message
        .as_ref()
        .map(|message| content_text(message.content.as_ref()))
        .unwrap_or_default();
    let mut text = clean_output(&content);
    if text.is_empty() {
        let reason = choice.finish_reason.as_deref().unwrap_or("未知");
        return Err(format!(
            "模型没有返回文字（finish_reason: {reason}）。\
             确认选的是支持图片输入的对话模型，或者换一张更清晰的图片。"
        ));
    }
    if choice.finish_reason.as_deref() == Some("length") {
        text.push_str("\n\n[云端模型到达输出上限，后面的内容可能没有识别完。]");
    }
    Ok(text)
}

async fn send_with_retry(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    body: &Value,
) -> Result<reqwest::Response, String> {
    let build = || {
        let request = client.post(url).json(body);
        if api_key.trim().is_empty() {
            request
        } else {
            request.bearer_auth(api_key.trim())
        }
    };
    match build().send().await {
        Ok(response) => Ok(response),
        Err(error) if !error.is_timeout() => {
            tokio::time::sleep(Duration::from_millis(400)).await;
            build()
                .send()
                .await
                .map_err(|error| format!("连接文字识别服务失败：{error}{}", source_chain(&error)))
        }
        Err(error) => Err(format!(
            "连接文字识别服务失败：{error}{}",
            source_chain(&error)
        )),
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Option<Vec<ChatChoice>>,
    /// 有的服务商失败时也给 200，只在 body 里放 error。
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: Option<ChatMessage>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatMessage {
    /// 标准是字符串；百炼等兼容服务偶尔给 `[{ "type": "text", "text": … }]`。
    content: Option<Value>,
}

#[derive(Deserialize)]
struct ApiError {
    message: Option<String>,
    code: Option<Value>,
}

impl ApiError {
    fn message(&self) -> Option<String> {
        let message = self
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let code = match self.code.as_ref() {
            Some(Value::String(code)) => Some(code.trim().to_string()).filter(|c| !c.is_empty()),
            Some(Value::Number(code)) => Some(code.to_string()),
            _ => None,
        };
        match (message, code) {
            (Some(message), Some(code)) => Some(format!("{message}（{code}）")),
            (Some(message), None) => Some(message.to_string()),
            (None, Some(code)) => Some(code),
            (None, None) => None,
        }
    }
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect(),
        Some(Value::Object(_)) => content
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

/// 去掉模型偶尔加上的 Markdown 代码围栏。只处理首尾这一种最常见的形式。
fn clean_output(text: &str) -> String {
    let text = text.trim();
    let Some(rest) = text.strip_prefix("```") else {
        return text.to_string();
    };
    if rest.is_empty() {
        return text.to_string();
    }
    let rest = match rest.split_once('\n') {
        Some((_, body)) => body,
        None => rest,
    };
    rest.strip_suffix("```")
        .unwrap_or(rest)
        .trim()
        .to_string()
}

fn looks_like_vision_rejection(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    (text.contains("image") || text.contains("vision") || text.contains("multimodal"))
        && (text.contains("support")
            || text.contains("invalid")
            || text.contains("not allowed")
            || text.contains("unable"))
}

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

fn snippet(text: &str, limit: usize) -> String {
    let mut out: String = text.trim().chars().take(limit).collect();
    if text.trim().chars().count() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_can_be_a_string_or_parts() {
        let string = serde_json::json!("你好");
        assert_eq!(content_text(Some(&string)), "你好");
        let parts = serde_json::json!([
            { "type": "text", "text": "第一段" },
            { "type": "text", "text": "第二段" }
        ]);
        assert_eq!(content_text(Some(&parts)), "第一段第二段");
        assert_eq!(content_text(None), "");
    }

    #[test]
    fn code_fences_are_stripped_but_plain_text_is_kept() {
        assert_eq!(clean_output("```text\n你好\n```"), "你好");
        assert_eq!(clean_output("```\n你好\n```"), "你好");
        assert_eq!(clean_output("  你好  "), "你好");
        assert_eq!(clean_output("```"), "```");
    }

    #[test]
    fn vision_rejection_hint_only_when_it_looks_relevant() {
        assert!(looks_like_vision_rejection(
            "invalid content: image input is not supported by this model"
        ));
        assert!(!looks_like_vision_rejection("invalid api key"));
    }

    #[test]
    fn error_message_keeps_code() {
        let parsed: ChatResponse =
            serde_json::from_str(r#"{"error":{"message":"bad key","code":"401"}}"#).unwrap();
        assert_eq!(
            parsed.error.as_ref().and_then(ApiError::message).unwrap(),
            "bad key（401）"
        );
    }
}
