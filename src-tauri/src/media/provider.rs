//! 图像生成。
//!
//! 两条分支，靠模型名分：
//!
//! - **Agnes**（`agnes-image-*`）：`/v1/images/generations` 的扩展形状——`size`
//!   是 `1K`–`4K`、另有 `ratio`，参考图放在 `extra_body.image` 里（data URI）。
//! - **通用 OpenAI 兼容**：`{model, prompt, n:1}`，`size` 只在形如 `1024x1024`
//!   时透传。这类接口没有统一的参考图字段，所以**带参考图时直接失败**，而不是
//!   悄悄把图丢掉生成一张不相干的。
//!
//! 返回的图片不一定是一段 base64：多数实现给 URL。URL 下载要过和抓网页同一道
//! 闸（`web::guard`），否则一张「生成的图片」的地址就能让 Kivai 去摸内网。

use crate::capture::{CapturedImage, MAX_FILE_BYTES};
use crate::media::settings::ResolvedMedia;
use crate::provider::{ensure_success, http_err, json_response, v1_path};
use crate::tools::ToolFailure;
use base64::Engine;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// 一次图像生成的输入。参考图只来自**用户这一条消息的附件**（由 runtime 决定）。
pub struct ImageRequest {
    pub prompt: String,
    /// Agnes：`1K|2K|3K|4K`；通用接口：可选的 `宽x高`。
    pub size: String,
    pub ratio: Option<String>,
    pub reference: Vec<CapturedImage>,
}

/// 生成出来的一张图，外加它在服务商那边的地址（有的话）。
///
/// 地址是给**视频工具**用的：Agnes 的图生视频只收公网 URL，而本地附件传不进去。
/// 这类地址通常会过期，所以只能紧接着用。
pub struct GeneratedImage {
    pub image: CapturedImage,
    pub remote_url: Option<String>,
}

pub fn is_agnes_image(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("agnes-image-")
}

/// 拼请求体。**纯函数**，不碰网络——这是这一层最值得单测的地方：
/// 字段名写错时服务商只会给一个没有上下文的 400。
pub fn image_body(model: &str, req: &ImageRequest) -> Result<Value, ToolFailure> {
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(ToolFailure::failed("提示词是空的，没法生成图片。"));
    }

    if is_agnes_image(model) {
        if !matches!(req.size.as_str(), "1K" | "2K" | "3K" | "4K") {
            return Err(ToolFailure::failed(format!(
                "图像尺寸只能是 1K / 2K / 3K / 4K，现在是「{}」。",
                req.size
            )));
        }
        if let Some(ratio) = &req.ratio
            && !is_ratio(ratio)
        {
            return Err(ToolFailure::failed(format!(
                "图像比例要写成「宽:高」，比如 1:1、16:9，现在是「{ratio}」。"
            )));
        }
        let mut body = json!({
            "model": model,
            "prompt": prompt,
            "size": req.size,
            "ratio": req.ratio.clone().unwrap_or_else(|| "1:1".to_string()),
            "extra_body": {
                // 要 URL：base64 会把整张图塞进 JSON，大图能到几十 MB。
                "response_format": "url",
            },
        });
        if !req.reference.is_empty() {
            body["extra_body"]["image"] = Value::Array(
                req.reference
                    .iter()
                    .map(|img| Value::String(data_uri(img)))
                    .collect(),
            );
        }
        return Ok(body);
    }

    // 通用 OpenAI 兼容接口。
    if !req.reference.is_empty() {
        return Err(ToolFailure::failed(
            "这个图像接口不支持参考图，只能用文字生成。要改图就换一个支持图生图的接入点，\
             或者去掉参考图重新生成。",
        ));
    }
    let mut body = json!({ "model": model, "prompt": prompt, "n": 1 });
    if is_wxh(&req.size) {
        body["size"] = Value::String(req.size.clone());
    }
    Ok(body)
}

/// 从返回里认出图片地址或 base64。
///
/// 三种形状都见过：`data[0].url`、`data[0].b64_json`，以及部分兼容实现用的
/// `data[0].image`（里面可能是 URL、data URI，或裸 base64）。
pub fn parse_image_response(v: &Value) -> Result<(ImagePayload, Option<String>), ToolFailure> {
    let first = v["data"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or_else(|| {
            let detail = crate::provider::api_error(v)
                .unwrap_or_else(|| v.to_string().chars().take(300).collect());
            ToolFailure::failed(format!("图像接口没有返回图片：{detail}"))
        })?;

    if let Some(url) = first["url"].as_str().filter(|s| !s.trim().is_empty()) {
        return Ok((ImagePayload::Url(url.to_string()), Some(url.to_string())));
    }
    if let Some(b64) = first["b64_json"].as_str().filter(|s| !s.trim().is_empty()) {
        return Ok((ImagePayload::Base64(b64.to_string()), None));
    }
    if let Some(image) = first["image"].as_str().filter(|s| !s.trim().is_empty()) {
        let s = image.trim();
        if s.starts_with("http://") || s.starts_with("https://") {
            return Ok((ImagePayload::Url(s.to_string()), Some(s.to_string())));
        }
        return Ok((ImagePayload::Base64(s.to_string()), None));
    }

    Err(ToolFailure::failed(
        "图像接口返回了 data，但里面既没有 url 也没有 b64_json。",
    ))
}

#[derive(Debug)]
pub enum ImagePayload {
    Url(String),
    Base64(String),
}

/// 发请求、取回图像字节、校验成 `CapturedImage`。
pub async fn generate_image(
    http: &reqwest::Client,
    media: &ResolvedMedia,
    req: &ImageRequest,
    cancel: &CancellationToken,
) -> Result<GeneratedImage, ToolFailure> {
    let body = image_body(&media.model, req)?;
    let url = v1_path(&media.base_url, "images/generations");

    let resp = crate::media::guarded(cancel, 180, "生成图片", async {
        let builder = http.post(&url).json(&body);
        let builder = auth(builder, &media.api_key);
        builder
            .send()
            .await
            .map_err(|e| http_err(e, "生成图片", &url))
    })
    .await?;
    let v = json_response(resp, &url, "生成图片")
        .await
        .map_err(|e| ToolFailure::failed(e.to_string()))?;
    let (payload, remote_url) = parse_image_response(&v)?;

    let bytes = match payload {
        ImagePayload::Url(u) => download_image(http, &u, cancel).await?,
        ImagePayload::Base64(b) => decode_base64(&b)?,
    };
    let image = crate::capture::from_generated(
        bytes,
        format!("图像模型「{}」生成的图片", media.model),
    )?;
    Ok(GeneratedImage { image, remote_url })
}

async fn download_image(
    http: &reqwest::Client,
    raw: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolFailure> {
    // 和抓网页同一道闸：只许 http/https、只许公网。地址来自服务商的返回，
    // 而兼容实现完全可能把用户可控的字符串原样回显。
    let url = crate::web::guard::check_url(raw)
        .await
        .map_err(|e| ToolFailure::failed(format!("图像地址不能用：{e}")))?;
    let resp = crate::media::guarded(cancel, 120, "下载图片", async {
        let r = http
            .get(url.clone())
            .send()
            .await
            .map_err(|e| http_err(e, "下载图片", url.as_str()))?;
        ensure_success(r, url.as_str(), "下载图片").await
    })
    .await?;

    if let Some(len) = resp.content_length()
        && len > MAX_FILE_BYTES
    {
        return Err(ToolFailure::failed(format!(
            "生成的图片有 {}，超过上限 {}。",
            crate::tools::human_size(len),
            crate::tools::human_size(MAX_FILE_BYTES)
        )));
    }
    let bytes = crate::media::guarded(cancel, 120, "下载图片", async {
        resp.bytes()
            .await
            .map_err(|e| http_err(e, "下载图片", url.as_str()))
    })
    .await?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "生成的图片有 {}，超过上限 {}。",
            crate::tools::human_size(bytes.len() as u64),
            crate::tools::human_size(MAX_FILE_BYTES)
        )));
    }
    Ok(bytes.to_vec())
}

fn decode_base64(raw: &str) -> Result<Vec<u8>, ToolFailure> {
    let s = raw.trim();
    // data URI 的 `data:image/png;base64,` 前缀。
    let s = s.split_once(',').map(|(_, body)| body).unwrap_or(s);
    let s = s.trim();
    let standard = base64::engine::general_purpose::STANDARD;
    let no_pad = base64::engine::general_purpose::STANDARD_NO_PAD;
    standard
        .decode(s)
        .or_else(|_| no_pad.decode(s.trim_end_matches('=')))
        .map_err(|e| ToolFailure::failed(format!("图像接口返回的 base64 解不开：{e}")))
}

fn data_uri(img: &CapturedImage) -> String {
    format!(
        "data:{};base64,{}",
        img.mime,
        base64::engine::general_purpose::STANDARD.encode(&img.bytes)
    )
}

fn is_ratio(s: &str) -> bool {
    match s.split_once(':') {
        Some((w, h)) => {
            !w.is_empty()
                && !h.is_empty()
                && w.chars().all(|c| c.is_ascii_digit())
                && h.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

fn is_wxh(s: &str) -> bool {
    match s.split_once('x').or_else(|| s.split_once('X')) {
        Some((w, h)) => {
            !w.is_empty()
                && !h.is_empty()
                && w.chars().all(|c| c.is_ascii_digit())
                && h.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

pub(super) fn auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    if api_key.trim().is_empty() {
        req
    } else {
        req.bearer_auth(api_key.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CapturedImage, ImageSource};

    fn img() -> CapturedImage {
        CapturedImage {
            source: ImageSource::Generated,
            caption: "测试".into(),
            mime: "image/png",
            width: 1,
            height: 1,
            bytes: vec![1, 2, 3],
            original: None,
            thumb: vec![],
            files: None,
        }
    }

    fn request(size: &str) -> ImageRequest {
        ImageRequest {
            prompt: "一只猫".into(),
            size: size.into(),
            ratio: None,
            reference: vec![],
        }
    }

    #[test]
    fn agnes_body_uses_its_own_fields() {
        let body = image_body("agnes-image-2.1-flash", &request("2K")).unwrap();
        assert_eq!(body["model"], "agnes-image-2.1-flash");
        assert_eq!(body["size"], "2K");
        assert_eq!(body["ratio"], "1:1");
        assert_eq!(body["extra_body"]["response_format"], "url");
        assert!(body["extra_body"].get("image").is_none());
    }

    #[test]
    fn agnes_reference_goes_into_extra_body() {
        let mut req = request("1K");
        req.reference = vec![img()];
        let body = image_body("agnes-image-2.1-flash", &req).unwrap();
        let images = body["extra_body"]["image"].as_array().unwrap();
        assert_eq!(images.len(), 1);
        assert!(images[0].as_str().unwrap().starts_with("data:image/png;base64,"));
    }

    #[test]
    fn agnes_rejects_unknown_size_and_ratio() {
        assert!(image_body("agnes-image-2.1-flash", &request("big")).is_err());
        let mut req = request("2K");
        req.ratio = Some("wide".into());
        assert!(image_body("agnes-image-2.1-flash", &req).is_err());
    }

    #[test]
    fn generic_body_keeps_plain_shape() {
        let body = image_body("dall-e-3", &request("2K")).unwrap();
        assert_eq!(body["model"], "dall-e-3");
        assert_eq!(body["n"], 1);
        // 1K/2K 不是这个接口认识的尺寸，不能硬塞
        assert!(body.get("size").is_none());

        let body = image_body("dall-e-3", &request("1024x1024")).unwrap();
        assert_eq!(body["size"], "1024x1024");
    }

    #[test]
    fn generic_rejects_reference() {
        let mut req = request("1024x1024");
        req.reference = vec![img()];
        let err = image_body("dall-e-3", &req).unwrap_err();
        assert!(err.message().contains("不支持参考图"), "{err}");
    }

    #[test]
    fn parses_url_b64_and_image_shapes() {
        let (payload, remote) =
            parse_image_response(&json!({ "data": [{ "url": "https://x.test/a.png" }] })).unwrap();
        assert!(matches!(payload, ImagePayload::Url(_)));
        assert_eq!(remote.as_deref(), Some("https://x.test/a.png"));

        let (payload, remote) =
            parse_image_response(&json!({ "data": [{ "b64_json": "AQID" }] })).unwrap();
        assert!(matches!(payload, ImagePayload::Base64(_)));
        assert!(remote.is_none());

        let (payload, remote) = parse_image_response(&json!({
            "data": [{ "image": "data:image/png;base64,AQID" }]
        }))
        .unwrap();
        assert!(matches!(payload, ImagePayload::Base64(_)));
        assert!(remote.is_none());

        let (payload, _) =
            parse_image_response(&json!({ "data": [{ "image": "https://x.test/b.png" }] }))
                .unwrap();
        assert!(matches!(payload, ImagePayload::Url(_)));
    }

    #[test]
    fn missing_data_is_an_error_with_vendor_message() {
        let err = parse_image_response(&json!({
            "error": { "message": "quota exceeded" }
        }))
        .unwrap_err();
        assert!(err.message().contains("quota exceeded"), "{err}");
    }

    #[test]
    fn decodes_data_uri_and_paddingless_base64() {
        assert_eq!(decode_base64("data:image/png;base64,AQID").unwrap(), vec![1, 2, 3]);
        assert_eq!(decode_base64("AQID").unwrap(), vec![1, 2, 3]);
        assert_eq!(decode_base64("AQI").unwrap(), vec![1, 2]);
    }
}
