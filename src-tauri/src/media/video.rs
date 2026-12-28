//! 视频生成：异步任务的公共管道（提交 → 轮询 → 重试/取消/超时 → 下载）。
//!
//! 具体接口形状由 [`super::video_api`] 的适配器决定：默认通用
//! `POST {base}/videos` → `GET {base}/videos/{id}`；Agnes 先试
//! `{根}/agnesapi?video_id=…`；火山方舟 / Seedance 走
//! `{base}/contents/generations/tasks`。**接口不绑定服务商**，这里只负责
//! 「同一个任务」的提交、等待和下载，绝不为了换适配器重新提交。
//!
//! ## 为什么图生视频只收公网 URL
//!
//! 视频素材字段（`first_frame` / `last_frame` / `images[]`）收的是 URL，服务商
//! 自己去下载：本机附件没有公网地址，本地路径 / data URI 也传不进去。图像工具
//! 返回的远程地址可以接着用（但那类地址会过期，得马上用）。

use crate::media::settings::ResolvedMedia;
use crate::media::video_api::{Ids, VideoApi};
use crate::provider::{ensure_success, http_err, json_response, normalize_base};
use crate::tools::ToolFailure;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

pub const POLL_INTERVAL: Duration = Duration::from_secs(2);
pub const POLL_LIMIT: Duration = Duration::from_secs(600);
const MAX_VIDEO_BYTES: u64 = 300 * 1024 * 1024;
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(300);

/// 一次视频生成的输入。
#[derive(Debug)]
pub struct VideoRequest {
    pub prompt: String,
    /// `text` / `keyframe` / `reference`
    pub mode: String,
    pub seconds: u32,
    pub size: String,
    pub aspect_ratio: Option<String>,
    /// 公网 https 地址。`keyframe` 取前两张作首/尾帧，`reference` 整组传进去。
    pub image_urls: Vec<String>,
}

/// 模型名是不是 Agnes 的视频模型。
///
/// 只在**没有 `videoApi` 声明**时用于推断默认适配器，不用来拒绝调用：其他
/// 服务商的模型同样会走通用接口，能不能用由提交/轮询的实际返回说话。
pub fn is_agnes(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("agnes-")
}

/// 所有视频适配器共用的输入校验：字段名各家的不同，但「能不能提交」是同一套。
///
/// 放在这里而不是各适配器里，避免通用接口和 Seedance 对「4–12 秒」「首尾帧最多
/// 两张」这些规则逐渐说两套话。
pub(crate) fn validate_request(req: &VideoRequest) -> Result<(), ToolFailure> {
    if req.prompt.trim().is_empty() {
        return Err(ToolFailure::failed("提示词是空的，没法生成视频。"));
    }
    if !(4..=12).contains(&req.seconds) {
        return Err(ToolFailure::failed(format!(
            "视频时长只能是 4–12 秒，现在是 {}。",
            req.seconds
        )));
    }

    for url in &req.image_urls {
        check_public_https(url)?;
    }

    match req.mode.as_str() {
        "text" => {
            if !req.image_urls.is_empty() {
                return Err(ToolFailure::failed(
                    "文本生视频不需要图片地址。要拿图片当参考就选 keyframe 或 reference 模式。",
                ));
            }
        }
        "keyframe" => {
            if req.image_urls.is_empty() {
                return Err(ToolFailure::failed(
                    "首尾帧模式需要至少一张公网图片地址。本机附件不能直接用——\
                     可以先用图像模型生成一张（它的结果里有远程地址），或者把图放到公网图床。",
                ));
            }
            if req.image_urls.len() > 2 {
                return Err(ToolFailure::failed(
                    "首尾帧模式最多两张图（首帧、尾帧），现在是三张以上。",
                ));
            }
        }
        "reference" => {
            if req.image_urls.is_empty() {
                return Err(ToolFailure::failed(
                    "参考图模式需要至少一张公网图片地址。本机附件不能直接用——\
                     可以先用图像模型生成一张，或者把图放到公网图床。",
                ));
            }
        }
        other => {
            return Err(ToolFailure::failed(format!(
                "视频模式只有 text / keyframe / reference，现在是「{other}」。"
            )));
        }
    }

    // keyframe 的宽高比由首帧图片决定，没有可传的字段；其他模式空字符串是
    // 明显的调用错误，早一点说清楚。
    if req.mode != "keyframe"
        && let Some(ar) = &req.aspect_ratio
        && ar.trim().is_empty()
    {
        return Err(ToolFailure::failed("比例不能是空字符串。"));
    }
    Ok(())
}

/// 拼通用异步视频接口的创建请求体。纯函数，方便离线测字段名。
pub fn create_body(model: &str, req: &VideoRequest) -> Result<Value, ToolFailure> {
    validate_request(req)?;
    let prompt = req.prompt.trim();

    let mut body = json!({
        "model": model,
        "prompt": prompt,
        "mode": req.mode,
        "seconds": req.seconds.to_string(),
        "size": if req.size.trim().is_empty() { "720P" } else { req.size.trim() },
    });
    // keyframe 模式的宽高比由首帧图片决定，服务商明确不接受 aspect_ratio
    // （传了直接 400）。不管调用方传没传，这里都不带这个字段。
    if req.mode != "keyframe" {
        if let Some(ar) = &req.aspect_ratio {
            body["aspect_ratio"] = Value::String(ar.trim().to_string());
        }
    }

    match req.mode.as_str() {
        "text" => {}
        "keyframe" => {
            body["first_frame"] = Value::String(req.image_urls[0].clone());
            if let Some(last) = req.image_urls.get(1) {
                body["last_frame"] = Value::String(last.clone());
            }
        }
        // `validate_request` 已经排除其他模式和空图片列表。
        _ => {
            body["images"] = Value::Array(
                req.image_urls
                    .iter()
                    .map(|u| Value::String(u.clone()))
                    .collect(),
            );
        }
    }
    Ok(body)
}

/// 公网 https 地址的**本地**校验（不解析 DNS）。
///
/// 这里挡的是「明显不是公网地址」的写法：`http://`、localhost、字面量内网 IP。
/// 域名解析到内网这种情况，服务商拉图时才会发生，我们控制不了；能做的
/// 是不主动把明显的内网地址交出去。
fn check_public_https(raw: &str) -> Result<(), ToolFailure> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|_| ToolFailure::failed(format!("图片地址看不懂：{raw}")))?;
    if url.scheme() != "https" {
        return Err(ToolFailure::failed(format!(
            "图片地址必须是公网 https 地址：{raw}"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ToolFailure::failed("图片地址里不能带用户名/密码。"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ToolFailure::failed("图片地址没有主机名。"))?;
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let local = h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h.ends_with(".lan")
        || h.ends_with(".home.arpa");
    if local {
        return Err(ToolFailure::failed(format!(
            "图片地址是本机/内网地址，服务商访问不到：{raw}"
        )));
    }
    if let Ok(ip) = h.parse::<IpAddr>()
        && crate::web::guard::forbidden_ip(ip)
    {
        return Err(ToolFailure::failed(format!(
            "图片地址是内网地址，服务商访问不到：{raw}"
        )));
    }
    Ok(())
}

/// 从提交/轮询的返回里取任务 id。
pub fn task_id(v: &Value) -> Option<String> {
    for candidate in [
        &v["id"],
        &v["video_id"],
        &v["task_id"],
        &v["data"]["id"],
        &v["data"]["video_id"],
        &v["data"]["task_id"],
    ] {
        if let Some(id) = id_value(candidate) {
            return Some(id);
        }
    }
    None
}

/// Agnes 的查询必须用 `video_id`：创建响应里 `id` / `task_id` 是任务号，
/// `video_id` 才是 `/agnesapi?video_id=…` 认的那个。两者可能不同。
pub fn agnes_video_id(v: &Value) -> Option<String> {
    for candidate in [&v["video_id"], &v["data"]["video_id"]] {
        if let Some(id) = id_value(candidate) {
            return Some(id);
        }
    }
    task_id(v)
}

fn id_value(candidate: &Value) -> Option<String> {
    if let Some(s) = candidate.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(s.to_string());
    }
    candidate.as_u64().map(|n| n.to_string())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Phase {
    Running(Option<u32>),
    Done(String),
    Failed(String),
}

/// 判定轮询返回处在哪一步。
///
/// 状态词各家的说法不统一，这里只认「明确完成 / 明确失败」，其余一律当作
/// 进行中——包括空状态。不要用 `internal_status`：它是内部实现细节，曾经
/// 出现过「对外 completed、内部还在转码」的返回。
pub fn phase(api: &dyn VideoApi, v: &Value) -> Phase {
    let raw = status_str(v);
    let status = raw.trim().to_ascii_lowercase();

    if matches!(
        status.as_str(),
        "completed" | "succeeded" | "success" | "done" | "finished"
    ) {
        return match api.result_url(v) {
            Some(url) => Phase::Done(url),
            // 带上适配器名字和返回内容：字段名各家不一样，下次再遇到能直接
            // 看出是哪一种接线、地址藏在哪。
            None => Phase::Failed(format!(
                "视频任务显示已完成，但返回里没有视频地址（当前适配器：{}）。服务商返回：{}",
                api.name(),
                excerpt(v)
            )),
        };
    }
    // `expired`（任务超时/过期）也是终态：不认它会被当成「进行中」，白等到
    // 10 分钟上限。火山方舟的 Seedance 就回这个状态。
    if matches!(
        status.as_str(),
        "failed" | "error" | "cancelled" | "canceled" | "expired"
    ) {
        let reason = failure_reason(v);
        return Phase::Failed(if reason.is_empty() {
            format!("视频任务失败（状态 {status}）。")
        } else {
            format!("视频任务失败：{reason}")
        });
    }
    // 没有状态但有地址：有的实现只在完成时给 URL。
    if status.is_empty()
        && let Some(url) = api.result_url(v)
    {
        return Phase::Done(url);
    }
    Phase::Running(progress(v))
}

fn status_str(v: &Value) -> String {
    for candidate in [
        &v["status"],
        &v["state"],
        &v["task_status"],
        &v["data"]["status"],
        &v["data"]["state"],
        &v["data"]["task_status"],
    ] {
        if let Some(s) = candidate.as_str() {
            return s.to_string();
        }
    }
    String::new()
}

fn progress(v: &Value) -> Option<u32> {
    for candidate in [&v["progress"], &v["data"]["progress"]] {
        if let Some(n) = candidate.as_u64() {
            return Some(n.min(100) as u32);
        }
        if let Some(f) = candidate.as_f64() {
            return Some(f.clamp(0.0, 100.0) as u32);
        }
        if let Some(s) = candidate.as_str() {
            let cleaned = s.trim().trim_end_matches('%');
            if let Ok(n) = cleaned.parse::<f64>() {
                return Some(n.clamp(0.0, 100.0) as u32);
            }
        }
    }
    None
}

fn failure_reason(v: &Value) -> String {
    for candidate in [
        &v["error"]["message"],
        &v["error"],
        &v["message"],
        &v["fail_reason"],
        &v["data"]["error"]["message"],
        &v["data"]["error"],
        &v["data"]["message"],
    ] {
        if let Some(s) = candidate.as_str().filter(|s| !s.trim().is_empty()) {
            return s.to_string();
        }
    }
    String::new()
}

/// 结果地址可能藏在这些位置——各家的字段名不一样，见过的都收一收。
pub fn result_url(v: &Value) -> Option<String> {
    let nonempty = |s: Option<&str>| s.filter(|s| !s.trim().is_empty()).map(str::to_string);
    // `remixed_from_video_id` 在 Agnes V2.0 里**装的是视频地址**（名字骗人）；
    // 也有的实现放来源视频 id，不是 http 开头的一律不要。
    let url_like = |s: Option<&str>| {
        s.filter(|s| s.trim().to_ascii_lowercase().starts_with("http"))
            .map(str::to_string)
    };

    for candidate in [
        &v["url"],
        &v["video_url"],
        &v["data"]["url"],
        &v["data"]["video_url"],
        &v["data"]["result"]["url"],
        &v["data"]["result"]["video_url"],
        &v["result"]["url"],
        &v["result"]["video_url"],
        &v["data"]["output_url"],
        &v["data"]["result_url"],
        // 部分网关把地址放在 metadata.url；2.5 的官方字段仍是顶层 url。
        &v["metadata"]["url"],
        &v["data"]["metadata"]["url"],
        &v["data"]["video"]["url"],
        &v["data"]["video"]["video_url"],
        // 火山方舟 / Seedance：成功时地址在 content.video_url。
        &v["content"]["video_url"],
    ] {
        if let Some(s) = nonempty(candidate.as_str()) {
            return Some(s);
        }
    }

    if let Some(s) = url_like(v["remixed_from_video_id"].as_str())
        .or_else(|| url_like(v["data"]["remixed_from_video_id"].as_str()))
    {
        return Some(s);
    }

    // `data.output` 可能是字符串，也可能是 `{ "url": ... }`。
    let output = &v["data"]["output"];
    if let Some(s) = nonempty(output.as_str()) {
        return Some(s);
    }
    if let Some(s) = nonempty(output["url"].as_str())
        .or_else(|| nonempty(output["video_url"].as_str()))
    {
        return Some(s);
    }

    // `data.outputs[0]` 同样两种形状。
    let first = &v["data"]["outputs"][0];
    if let Some(s) = nonempty(first.as_str()) {
        return Some(s);
    }
    if let Some(s) = nonempty(first["url"].as_str())
        .or_else(|| nonempty(first["video_url"].as_str()))
    {
        return Some(s);
    }
    None
}

/// 提交任务、轮询到完成，返回结果视频的远程地址。
pub async fn run(
    http: &reqwest::Client,
    media: &ResolvedMedia,
    req: &VideoRequest,
    cancel: &CancellationToken,
    progress_fn: &(dyn Fn(Option<u32>, &str) + Send + Sync),
) -> Result<String, ToolFailure> {
    // 适配器只决定「这次接口长什么样」；提交、轮询、重试、下载都是公共管道。
    // 选定之后整次任务都用它，绝不会拿另一个适配器重新提交（那会重复计费）。
    let api = media.video_api.adapter();
    let body = api.create_body(&media.model, req)?;
    let url = api.create_url(&media.base_url);
    let resp = crate::media::guarded(cancel, 120, "提交视频任务", async {
        let mut builder = http.post(&url).json(&body);
        if !media.api_key.trim().is_empty() {
            builder = builder.bearer_auth(media.api_key.trim());
        }
        builder
            .send()
            .await
            .map_err(|e| http_err(e, "提交视频任务", &url))
    })
    .await?;
    let created = json_response(resp, &url, "提交视频任务")
        .await
        .map_err(|e| ToolFailure::failed(e.to_string()))?;
    // Agnes 的 `/agnesapi` 认 `video_id`，通用 `/videos/{id}` 认任务号。
    // 适配器自己决定用哪个，公共管道只负责把两个都交给它。
    let ids = Ids::from_created(&created);
    if ids.any().is_none() {
        return Err(ToolFailure::failed(format!(
            "视频任务提交成功，但返回里没有任务 id：{}",
            excerpt(&created)
        )));
    }

    progress_fn(Some(0), "已提交，等待生成");
    let started = Instant::now();
    // 一个适配器可能给出多个轮询形状（Agnes：先 agnesapi，再通用）。
    // 换形状只是换查询地址，任务号不变，不会重新提交。
    let candidates = api.poll_urls(&media.base_url, &ids, &media.model);
    if candidates.is_empty() {
        return Err(ToolFailure::failed(
            "视频任务提交成功，但当前适配器没有可用的轮询地址。",
        ));
    }
    let mut shape = 0usize;
    // 前一个形状报「已完成但没有地址」时留一句原始说明；后一个形状也拿不到
    // 地址时，这句比一个 404 更有用。
    let mut pending_note: Option<String> = None;
    let mut failures = 0u32;

    loop {
        if started.elapsed() > POLL_LIMIT {
            return Err(ToolFailure::failed(
                "视频生成超过 10 分钟还没有结果，已停止等待。任务可能还在服务商那边跑，\
                 稍后可以去它的控制台看看。",
            ));
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(ToolFailure::failed("已中断。")),
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }

        let poll_url = &candidates[shape];

        match get_json(http, poll_url, &media.api_key, cancel).await {
            Err((status, e)) => {
                if shape + 1 < candidates.len() {
                    // 当前形状不通就试下一个，不计入失败次数。
                    shape += 1;
                    continue;
                }
                if let Some(original) = pending_note.take() {
                    return Err(ToolFailure::failed(original));
                }
                let transient = status.map(|s| {
                    matches!(s, 408 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524)
                });
                if transient.unwrap_or(true) {
                    failures += 1;
                    if failures >= 8 {
                        return Err(ToolFailure::failed(format!(
                            "{}（已重试 {failures} 次）",
                            e.message()
                        )));
                    }
                    let backoff = Duration::from_secs(1u64 << failures.min(4));
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(ToolFailure::failed("已中断。")),
                        _ = tokio::time::sleep(backoff) => {}
                    }
                } else {
                    return Err(e);
                }
            }
            Ok(v) => {
                failures = 0;
                match phase(api, &v) {
                    Phase::Running(p) => {
                        // 已经知道前一个形状完成了，后一个形状却还在「进行中」：
                        // 别让它再耗十分钟，直接带着原始返回失败。
                        if let Some(original) = pending_note.take() {
                            return Err(ToolFailure::failed(original));
                        }
                        progress_fn(p, "生成中…");
                    }
                    Phase::Done(result) => {
                        progress_fn(Some(100), "已生成");
                        return Ok(result);
                    }
                    Phase::Failed(msg) => {
                        // 「已完成但没有地址」：换下一个形状再问一次。
                        if shape + 1 < candidates.len() && msg.contains("没有视频地址") {
                            pending_note = Some(msg);
                            shape += 1;
                            continue;
                        }
                        return Err(ToolFailure::failed(msg));
                    }
                }
            }
        }
    }
}

pub(crate) fn agnes_poll_url(base: &str, id: &str, model: &str) -> String {
    let root = normalize_base(base);
    let root = root.strip_suffix("/v1").unwrap_or(&root);
    format!(
        "{root}/agnesapi?video_id={}&model_name={}",
        encode_query(id),
        encode_query(model)
    )
}

/// 只转义 query 里非 `unreserved` 的字节。id / 模型名通常只有字母数字和 `.-_`，
/// 这里不引整个 url crate 的 form 编码，免得把空格变成 `+`。
pub(crate) fn encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn get_json(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    cancel: &CancellationToken,
) -> std::result::Result<Value, (Option<u16>, ToolFailure)> {
    let fut = async {
        // 轮询和提交一样要带鉴权。少这个头，Agnes 的视频查询会回
        // 401「未提供令牌」——提交成功、一到查询就断。
        let mut builder = http.get(url);
        if !api_key.trim().is_empty() {
            builder = builder.bearer_auth(api_key.trim());
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| (None, ToolFailure::failed(http_err(e, "查询视频进度", url).to_string())))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err((
                Some(status.as_u16()),
                ToolFailure::failed(format!(
                    "查询视频进度失败：HTTP {}。{}",
                    status.as_u16(),
                    body.chars().take(200).collect::<String>()
                )),
            ));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| (Some(status.as_u16()), ToolFailure::failed(
                format!("查询视频进度的返回不是合法 JSON（{e}）。")
            )))
    };

    tokio::select! {
        _ = cancel.cancelled() => Err((None, ToolFailure::failed("已中断。"))),
        r = tokio::time::timeout(Duration::from_secs(30), fut) => match r {
            Ok(v) => v,
            Err(_) => Err((None, ToolFailure::failed("查询视频进度超时。")))
        },
    }
}

/// 视频文件的后缀只能落在这几个里（`open_media` 也按这一组白名单）。
pub fn extension(url: &str) -> &'static str {
    let path = reqwest::Url::parse(url)
        .ok()
        .map(|u| u.path().to_string())
        .unwrap_or_default();
    match path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" => "mp4",
        "webm" => "webm",
        "mov" => "mov",
        "m4v" => "m4v",
        _ => "mp4",
    }
}

/// 流式下载到 `path`。上限 300 MB、总超时 5 分钟；失败或取消会删掉半截文件。
pub async fn download_to(
    http: &reqwest::Client,
    raw_url: &str,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<u64, ToolFailure> {
    let url = crate::web::guard::check_url(raw_url)
        .await
        .map_err(|e| ToolFailure::failed(format!("视频地址不能用：{e}")))?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video.mp4".to_string());
    let temp = path.with_file_name(format!("{file_name}.part"));
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| ToolFailure::failed(format!("建不了视频目录：{e}")))?;
    }

    let copy = async {
        let resp = http
            .get(url.clone())
            .send()
            .await
            .map_err(|e| ToolFailure::failed(http_err(e, "下载视频", url.as_str()).to_string()))?;
        let resp = ensure_success(resp, url.as_str(), "下载视频")
            .await
            .map_err(|e| ToolFailure::failed(e.to_string()))?;
        if let Some(len) = resp.content_length()
            && len > MAX_VIDEO_BYTES
        {
            return Err(ToolFailure::failed(format!(
                "视频有 {}，超过上限 {}。",
                crate::tools::human_size(len),
                crate::tools::human_size(MAX_VIDEO_BYTES)
            )));
        }

        let mut file = tokio::fs::File::create(&temp)
            .await
            .map_err(|e| ToolFailure::failed(format!("写不了视频文件：{e}")))?;
        let mut stream = resp.bytes_stream();
        let mut written: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                ToolFailure::failed(format!("下载视频中断：{e}"))
            })?;
            written += chunk.len() as u64;
            if written > MAX_VIDEO_BYTES {
                return Err(ToolFailure::failed(format!(
                    "视频超过 {} 的上限，已停止下载。",
                    crate::tools::human_size(MAX_VIDEO_BYTES)
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| ToolFailure::failed(format!("写视频文件失败：{e}")))?;
        }
        file.flush()
            .await
            .map_err(|e| ToolFailure::failed(format!("写视频文件失败：{e}")))?;
        Ok(written)
    };

    let result = tokio::select! {
        _ = cancel.cancelled() => Err(ToolFailure::failed("已中断。")),
        r = tokio::time::timeout(DOWNLOAD_LIMIT, copy) => match r {
            Ok(v) => v,
            Err(_) => Err(ToolFailure::failed("下载视频超过 5 分钟，已停止。")),
        },
    };
    let written = match result {
        Ok(n) => n,
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp).await;
            let _ = tokio::fs::remove_file(path).await;
            return Err(e);
        }
    };
    tokio::fs::rename(&temp, path)
        .await
        .map_err(|e| ToolFailure::failed(format!("保存视频失败：{e}")))?;
    Ok(written)
}

fn excerpt(v: &Value) -> String {
    v.to_string().chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::video_api::VideoApiKind;

    fn generic() -> &'static dyn VideoApi {
        VideoApiKind::Generic.adapter()
    }

    fn request(mode: &str) -> VideoRequest {
        VideoRequest {
            prompt: "一只猫在跑".into(),
            mode: mode.into(),
            seconds: 5,
            size: "720P".into(),
            aspect_ratio: None,
            image_urls: vec![],
        }
    }

    #[test]
    fn text_mode_body() {
        let body = create_body("agnes-video-v2.0", &request("text")).unwrap();
        assert_eq!(body["mode"], "text");
        assert_eq!(body["seconds"], "5");
        assert_eq!(body["size"], "720P");
        assert!(body.get("images").is_none());
        assert!(body.get("first_frame").is_none());
    }

    #[test]
    fn keyframe_maps_first_and_last() {
        let mut req = request("keyframe");
        req.image_urls = vec![
            "https://img.test/a.png".into(),
            "https://img.test/b.png".into(),
        ];
        let body = create_body("agnes-video-v2.0", &req).unwrap();
        assert_eq!(body["first_frame"], "https://img.test/a.png");
        assert_eq!(body["last_frame"], "https://img.test/b.png");

        req.image_urls.truncate(1);
        let body = create_body("agnes-video-v2.0", &req).unwrap();
        assert!(body.get("last_frame").is_none());
    }

    #[test]
    fn keyframe_drops_aspect_ratio() {
        // Agnes 的视频接口在 keyframe 模式下收到 aspect_ratio 会直接 400：
        // 宽高比只能跟随首帧图片。调用方传了也要在这里丢掉。
        let mut req = request("keyframe");
        req.image_urls = vec!["https://img.test/a.png".into()];
        req.aspect_ratio = Some("16:9".into());
        let body = create_body("agnes-video-v2.0", &req).unwrap();
        assert!(body.get("aspect_ratio").is_none());

        // 其他模式照常带上。
        req.mode = "reference".into();
        let body = create_body("agnes-video-v2.0", &req).unwrap();
        assert_eq!(body["aspect_ratio"], "16:9");
    }

    #[test]
    fn reference_puts_images() {
        let mut req = request("reference");
        req.image_urls = vec!["https://img.test/a.png".into()];
        let body = create_body("agnes-video-v2.0", &req).unwrap();
        assert_eq!(body["images"][0], "https://img.test/a.png");
    }

    #[test]
    fn rejects_local_or_plain_http_urls() {
        for bad in [
            "http://img.test/a.png",
            "https://localhost/a.png",
            "https://127.0.0.1/a.png",
            "https://192.168.1.2/a.png",
        ] {
            let mut req = request("reference");
            req.image_urls = vec![bad.into()];
            assert!(create_body("agnes-video-v2.0", &req).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_bad_mode_and_seconds() {
        assert!(create_body("agnes-video-v2.0", &request("sticker")).is_err());
        let mut req = request("text");
        req.seconds = 2;
        assert!(create_body("agnes-video-v2.0", &req).is_err());
    }

    #[test]
    fn task_id_shapes() {
        assert_eq!(task_id(&json!({ "id": "a" })).as_deref(), Some("a"));
        assert_eq!(task_id(&json!({ "video_id": "b" })).as_deref(), Some("b"));
        assert_eq!(task_id(&json!({ "task_id": "c" })).as_deref(), Some("c"));
        assert_eq!(task_id(&json!({ "data": { "id": "d" } })).as_deref(), Some("d"));
        assert_eq!(task_id(&json!({ "id": 7 })).as_deref(), Some("7"));
        assert!(task_id(&json!({ "ok": true })).is_none());
    }

    #[test]
    fn agnes_polls_by_video_id_not_task_id() {
        // 创建响应里两个号可能不同，<agnesapi> 只认 video_id。
        let created = json!({ "id": "task_a", "task_id": "task_a", "video_id": "video_b" });
        assert_eq!(agnes_video_id(&created).as_deref(), Some("video_b"));
        // 没有 video_id 时退回任务号。
        assert_eq!(agnes_video_id(&json!({ "id": "task_a" })).as_deref(), Some("task_a"));
        assert_eq!(
            agnes_video_id(&json!({ "data": { "video_id": "video_c" } })).as_deref(),
            Some("video_c")
        );
    }

    #[test]
    fn phase_recognises_aliases() {
        for s in ["completed", "succeeded", "success", "done", "finished", "COMPLETED"] {
            let v = json!({ "status": s, "url": "https://cdn.test/v.mp4" });
            assert_eq!(
                phase(generic(), &v),
                Phase::Done("https://cdn.test/v.mp4".into()),
                "{s}"
            );
        }
        for s in ["failed", "error", "cancelled", "canceled"] {
            assert!(
                matches!(phase(generic(), &json!({ "status": s })), Phase::Failed(_)),
                "{s}"
            );
        }
        for s in ["queued", "pending", "in_progress", "processing"] {
            assert!(
                matches!(phase(generic(), &json!({ "status": s })), Phase::Running(_)),
                "{s}"
            );
        }
        // 任务过期是终态，不能当成还在跑。
        assert!(matches!(
            phase(generic(), &json!({ "status": "expired" })),
            Phase::Failed(_)
        ));
    }

    #[test]
    fn phase_ignores_internal_status() {
        let v = json!({
            "status": "completed",
            "internal_status": "transcoding",
            "data": { "video_url": "https://cdn.test/v.mp4" },
        });
        assert_eq!(
            phase(generic(), &v),
            Phase::Done("https://cdn.test/v.mp4".into())
        );
    }

    #[test]
    fn result_url_shapes() {
        assert_eq!(
            result_url(&json!({ "data": { "output": "https://x/a.mp4" } })).as_deref(),
            Some("https://x/a.mp4")
        );
        assert_eq!(
            result_url(&json!({ "data": { "output": { "url": "https://x/b.mp4" } } })).as_deref(),
            Some("https://x/b.mp4")
        );
        assert_eq!(
            result_url(&json!({ "data": { "outputs": [{ "url": "https://x/c.mp4" }] } }))
                .as_deref(),
            Some("https://x/c.mp4")
        );
        assert_eq!(
            result_url(&json!({ "data": { "result": { "url": "https://x/d.mp4" } } })).as_deref(),
            Some("https://x/d.mp4")
        );
        // Agnes V2.0 的地址藏在名字很怪的 remixed_from_video_id 里。
        assert_eq!(
            result_url(&json!({
                "status": "completed",
                "remixed_from_video_id": "https://storage.test/e.mp4"
            }))
            .as_deref(),
            Some("https://storage.test/e.mp4")
        );
        // 有的网关放 metadata.url。
        assert_eq!(
            result_url(&json!({ "metadata": { "url": "https://x/f.mp4" } })).as_deref(),
            Some("https://x/f.mp4")
        );
        assert_eq!(
            result_url(&json!({ "data": { "metadata": { "url": "https://x/g.mp4" } } }))
                .as_deref(),
            Some("https://x/g.mp4")
        );
        assert_eq!(
            result_url(&json!({ "data": { "result": { "video_url": "https://x/h.mp4" } } }))
                .as_deref(),
            Some("https://x/h.mp4")
        );
        // 火山方舟 / Seedance：成功返回把地址放在 content.video_url。
        assert_eq!(
            result_url(&json!({
                "status": "succeeded",
                "content": { "video_url": "https://x/i.mp4" }
            }))
            .as_deref(),
            Some("https://x/i.mp4")
        );
        // 不是 URL 的 remixed_from_video_id（来源视频 id）不能当地址用。
        assert!(result_url(&json!({ "remixed_from_video_id": "video_abc" })).is_none());
    }

    #[test]
    fn completed_without_url_fails_loudly() {
        assert!(matches!(
            phase(generic(), &json!({ "status": "completed" })),
            Phase::Failed(_)
        ));
    }

    #[test]
    fn progress_accepts_number_and_string() {
        assert_eq!(progress(&json!({ "progress": 42 })), Some(42));
        assert_eq!(progress(&json!({ "data": { "progress": "37%" } })), Some(37));
        assert_eq!(progress(&json!({ "progress": 180 })), Some(100));
        assert_eq!(progress(&json!({ "nothing": true })), None);
    }

    #[test]
    fn agnes_poll_url_strips_v1() {
        assert_eq!(
            agnes_poll_url("https://api.agnes-ai.cn/v1/", "abc", "agnes-video-v2.0"),
            "https://api.agnes-ai.cn/agnesapi?video_id=abc&model_name=agnes-video-v2.0"
        );
    }

    #[test]
    fn extension_whitelist() {
        assert_eq!(extension("https://x/a.mp4"), "mp4");
        assert_eq!(extension("https://x/a.webm?sig=1"), "webm");
        assert_eq!(extension("https://x/a.exe"), "mp4");
        assert_eq!(extension("not a url"), "mp4");
    }

    #[test]
    fn agnes_name_detection() {
        // 模型名只决定先试哪种轮询形状，不再用来拒绝别的服务商。
        assert!(is_agnes("agnes-video-v2.0"));
        assert!(!is_agnes("veo-3"));
        assert!(!is_agnes("kling-video"));
    }
}
