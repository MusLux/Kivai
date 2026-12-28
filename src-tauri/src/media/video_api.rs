//! 视频接口适配器：只描述「一家服务商的异步视频接口长什么样」。
//!
//! 提交、轮询节奏、重试、取消、超时、下载都不在这里——那些是 [`super::video`]
//! 的公共管道。这里只回答四个问题：
//!
//! 1. 提交地址和请求体（默认都一样，特殊服务商可以覆盖）；
//! 2. 轮询地址有哪几种候选形状，按什么顺序试；
//! 3. 轮询返回里结果地址藏在哪；
//! 4. 这个适配器叫什么（报错时让用户知道是哪种接线出了问题）。
//!
//! ## 怎么选适配器
//!
//! `models.yml` 里那个模型条目可以写 `videoApi: agnes`。没写时按模型名 /
//! 接入点域名推断；再认不出来就是通用异步视频适配器。声明优先于推断，
//! 因为推断只是「见过的名字」的兜底，用户明确写下的才算数。
//!
//! 适配器**只在视频生成工具这一条链路里用**：对话协议、图像、语音各有自己的
//! 适配层，它们互不相干。
//!
//! ## 候选形状不等于重新提交
//!
//! 一个适配器可以给出多个轮询地址。前一个形状 HTTP 失败、或者已经报「完成但
//! 没有地址」时换下一个——任务号没变，不会重新提交、不会重复计费。轮询地址
//! 全部试完才按原来的重试/失败逻辑收尾。

use crate::media::video::{
    VideoRequest, agnes_video_id, agnes_poll_url, create_body, is_agnes, task_id,
    validate_request,
};
use crate::provider::{normalize_base, v1_path};
use crate::tools::ToolFailure;
use serde_json::{Value, json};

/// 视频接口家族。存在 `ProviderModel.video_api` 里的是字符串，这里负责翻译。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoApiKind {
    /// 通用异步视频：`POST /v1/videos` → `GET /v1/videos/{id}`。
    #[default]
    Generic,
    /// Agnes：提交仍走 `/v1/videos`，查询优先走 `/agnesapi?video_id=…`。
    Agnes,
    /// 火山方舟 / Seedance：`POST /contents/generations/tasks`，body 是
    /// `model + content[]`，结果在 `content.video_url`。
    Seedance,
}

impl VideoApiKind {
    /// 选定适配器：声明 > 模型名/域名推断 > 通用。
    pub fn resolve(declared: Option<&str>, model: &str, base_url: &str) -> Self {
        match declared.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("agnes") => Self::Agnes,
            Some("seedance") => Self::Seedance,
            Some("generic") => Self::Generic,
            // 空 / 不认识的值都回退到推断：写错一个词不该让视频工具直接不可用。
            _ => Self::detect(model, base_url),
        }
    }

    /// 只看模型名和接入点域名的兜底推断。
    ///
    /// 以前 `agnes-*` 只是「先试 agnesapi」，现在成为默认适配器；域名也认，
    /// 因为模型可能叫别的名字（比如网关改过名），但地址还是 Agnes 的。
    /// Seedance 看模型名里的 `seedance`，覆盖 `doubao-seedance-*` /
    /// `dreamina-seedance-*`；不按域名认，因为方舟同一个域名也跑对话模型。
    pub fn detect(model: &str, base_url: &str) -> Self {
        let name = model.trim().to_ascii_lowercase();
        if is_agnes(model) || base_url.to_ascii_lowercase().contains("agnes-ai.") {
            Self::Agnes
        } else if name.contains("seedance") {
            Self::Seedance
        } else {
            Self::Generic
        }
    }

    pub fn adapter(self) -> &'static dyn VideoApi {
        match self {
            Self::Generic => &GENERIC,
            Self::Agnes => &AGNES,
            Self::Seedance => &SEEDANCE,
        }
    }
}

/// 从提交返回里取到的两种 id。
///
/// Agnes 的 `video_id` 和任务号可能不同；通用接口只用任务号。两个都留着，
/// 由适配器决定用哪个。
pub struct Ids {
    /// 通用任务号（`id` / `task_id` / `video_id` 按原顺序取第一个）。
    pub task: Option<String>,
    /// Agnes 查询用的 `video_id`（没有时退回任务号）。
    pub video: Option<String>,
}

impl Ids {
    pub fn from_created(v: &Value) -> Self {
        Self {
            task: task_id(v),
            video: agnes_video_id(v),
        }
    }

    /// 有没有可用的 id。两种取法最终都会退回任务号，所以任一个非空即可。
    pub fn any(&self) -> Option<&str> {
        self.task.as_deref().or(self.video.as_deref())
    }
}

/// 一家服务商的视频接口形状。
pub trait VideoApi: Sync {
    /// 报错里用的名字。
    fn name(&self) -> &'static str;

    /// 提交任务的请求体。默认就是通用形状。
    fn create_body(&self, model: &str, req: &VideoRequest) -> Result<Value, ToolFailure> {
        create_body(model, req)
    }

    /// 提交任务的地址。默认 `POST {base}/videos`。
    fn create_url(&self, base: &str) -> String {
        v1_path(base, "videos")
    }

    /// 轮询候选地址，按尝试顺序排列。
    fn poll_urls(&self, base: &str, ids: &Ids, model: &str) -> Vec<String>;

    /// 从轮询返回里取结果视频地址。
    fn result_url(&self, v: &Value) -> Option<String>;
}

/// 通用异步视频接口：目前大多数 OpenAI 兼容视频都是这个形状。
struct GenericVideoApi;

static GENERIC: GenericVideoApi = GenericVideoApi;

impl VideoApi for GenericVideoApi {
    fn name(&self) -> &'static str {
        "通用异步视频"
    }

    fn poll_urls(&self, base: &str, ids: &Ids, _model: &str) -> Vec<String> {
        let Some(id) = ids.task.as_deref().or(ids.video.as_deref()) else {
            return Vec::new();
        };
        vec![format!(
            "{}/{}",
            v1_path(base, "videos"),
            crate::media::video::encode_query(id)
        )]
    }

    fn result_url(&self, v: &Value) -> Option<String> {
        super::video::result_url(v)
    }
}

/// Agnes 的视频接口。
///
/// 创建任务仍是 `POST /v1/videos`，但查询认 `video_id` 而不是任务号，地址是
/// `{根}/agnesapi?video_id=…&model_name=…`。如果这个形状不通（401/404/「完成
/// 但没有地址」），再用通用形状问一次同一个任务。
struct AgnesVideoApi;

static AGNES: AgnesVideoApi = AgnesVideoApi;

impl VideoApi for AgnesVideoApi {
    fn name(&self) -> &'static str {
        "Agnes 视频"
    }

    fn poll_urls(&self, base: &str, ids: &Ids, model: &str) -> Vec<String> {
        let Some(video_id) = ids.video.as_deref().or(ids.task.as_deref()) else {
            return Vec::new();
        };
        let mut urls = vec![agnes_poll_url(base, video_id, model)];
        // 通用形状用任务号；没有时退回同一个 id。
        let task_id = ids.task.as_deref().unwrap_or(video_id);
        let generic = format!(
            "{}/{}",
            v1_path(base, "videos"),
            crate::media::video::encode_query(task_id)
        );
        if urls.last() != Some(&generic) {
            urls.push(generic);
        }
        urls
    }

    fn result_url(&self, v: &Value) -> Option<String> {
        super::video::result_url(v)
    }
}

/// 火山方舟 / Seedance 的视频接口。
///
/// 和通用接口的区别不只在路径：请求体是 `model + content[]`，时长字段叫
/// `duration`（整数秒）、分辨率叫 `resolution`（小写）、比例叫 `ratio`；
/// 首帧/尾帧/参考图通过数组项的 `role` 区分。查询地址按任务 id 拼在
/// `/contents/generations/tasks/{id}`。
struct SeedanceVideoApi;

static SEEDANCE: SeedanceVideoApi = SeedanceVideoApi;

impl VideoApi for SeedanceVideoApi {
    fn name(&self) -> &'static str {
        "Seedance 视频"
    }

    fn create_body(&self, model: &str, req: &VideoRequest) -> Result<Value, ToolFailure> {
        seedance_body(model, req)
    }

    fn create_url(&self, base: &str) -> String {
        format!("{}/contents/generations/tasks", normalize_base(base))
    }

    fn poll_urls(&self, base: &str, ids: &Ids, _model: &str) -> Vec<String> {
        let Some(id) = ids.task.as_deref().or(ids.video.as_deref()) else {
            return Vec::new();
        };
        vec![format!(
            "{}/contents/generations/tasks/{}",
            normalize_base(base),
            crate::media::video::encode_query(id)
        )]
    }

    fn result_url(&self, v: &Value) -> Option<String> {
        // 公共解析已经包含 `content.video_url`（Seedance 的成功返回）。
        super::video::result_url(v)
    }
}

/// 把 Kivai 的统一输入翻译成方舟的 `content[]` 形状。
fn seedance_body(model: &str, req: &VideoRequest) -> Result<Value, ToolFailure> {
    validate_request(req)?;

    let mut content = vec![json!({
        "type": "text",
        "text": req.prompt.trim(),
    })];
    match req.mode.as_str() {
        "text" => {}
        "keyframe" => {
            content.push(image_item(&req.image_urls[0], "first_frame"));
            if let Some(last) = req.image_urls.get(1) {
                content.push(image_item(last, "last_frame"));
            }
        }
        // `validate_request` 已经排除其他模式和空图片列表。
        _ => {
            for url in &req.image_urls {
                content.push(image_item(url, "reference_image"));
            }
        }
    }

    let resolution = if req.size.trim().is_empty() {
        "720p".to_string()
    } else {
        req.size.trim().to_ascii_lowercase()
    };
    let mut body = json!({
        "model": model,
        "content": content,
        "duration": req.seconds,
        "resolution": resolution,
    });
    // keyframe 的比例由首帧图片决定；方舟的示例同样用 adaptive/不传 ratio。
    if req.mode != "keyframe"
        && let Some(ar) = &req.aspect_ratio
    {
        body["ratio"] = Value::String(ar.trim().to_string());
    }
    Ok(body)
}

fn image_item(url: &str, role: &str) -> Value {
    json!({
        "type": "image_url",
        "image_url": { "url": url },
        "role": role,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn declared_api_wins_over_detection() {
        assert_eq!(
            VideoApiKind::resolve(Some("agnes"), "veo-3", "https://api.example/v1"),
            VideoApiKind::Agnes
        );
        assert_eq!(
            VideoApiKind::resolve(Some("generic"), "agnes-video-v2.0", "https://api.agnes-ai.cn/v1"),
            VideoApiKind::Generic
        );
        // 空 / 写错都回退推断。
        assert_eq!(
            VideoApiKind::resolve(Some("  "), "agnes-video-v2.0", ""),
            VideoApiKind::Agnes
        );
        assert_eq!(
            VideoApiKind::resolve(Some("agness"), "veo-3", "https://x.test/v1"),
            VideoApiKind::Generic
        );
    }

    #[test]
    fn detection_by_model_name_and_host() {
        assert_eq!(
            VideoApiKind::detect("agnes-video-v2.0", "https://api.example/v1"),
            VideoApiKind::Agnes
        );
        assert_eq!(
            VideoApiKind::detect("some-video", "https://api.agnes-ai.cn/v1"),
            VideoApiKind::Agnes
        );
        assert_eq!(
            VideoApiKind::detect("veo-3", "https://api.example/v1"),
            VideoApiKind::Generic
        );
    }

    #[test]
    fn generic_polls_by_task_id_only() {
        let ids = Ids::from_created(&json!({ "id": "task_a", "video_id": "video_b" }));
        assert_eq!(
            GENERIC.poll_urls("https://api.test/v1", &ids, "veo-3"),
            vec!["https://api.test/v1/videos/task_a"]
        );
    }

    #[test]
    fn agnes_polls_by_video_id_then_generic() {
        let ids = Ids::from_created(&json!({ "id": "task_a", "video_id": "video_b" }));
        let urls = AGNES.poll_urls("https://api.agnes-ai.cn/v1/", &ids, "agnes-video-v2.0");
        assert_eq!(
            urls,
            vec![
                "https://api.agnes-ai.cn/agnesapi?video_id=video_b&model_name=agnes-video-v2.0",
                "https://api.agnes-ai.cn/v1/videos/task_a",
            ]
        );
    }

    #[test]
    fn agnes_falls_back_to_task_when_no_video_id() {
        let ids = Ids::from_created(&json!({ "id": "task_a" }));
        let urls = AGNES.poll_urls("https://api.test/v1", &ids, "agnes-video-v2.0");
        assert_eq!(
            urls,
            vec![
                "https://api.test/agnesapi?video_id=task_a&model_name=agnes-video-v2.0",
                "https://api.test/v1/videos/task_a",
            ]
        );
    }

    #[test]
    fn no_ids_means_no_poll_urls() {
        let ids = Ids::from_created(&json!({ "ok": true }));
        assert!(ids.any().is_none());
        assert!(GENERIC.poll_urls("https://api.test/v1", &ids, "m").is_empty());
        assert!(AGNES.poll_urls("https://api.test/v1", &ids, "m").is_empty());
        assert!(SEEDANCE.poll_urls("https://api.test/v1", &ids, "m").is_empty());
    }

    #[test]
    fn seedance_detected_by_name_or_declaration() {
        assert_eq!(
            VideoApiKind::resolve(Some("seedance"), "veo-3", ""),
            VideoApiKind::Seedance
        );
        assert_eq!(
            VideoApiKind::detect("doubao-seedance-2-0-260128", ""),
            VideoApiKind::Seedance
        );
        assert_eq!(
            VideoApiKind::detect("Dreamina-Seedance-2-5-260628", ""),
            VideoApiKind::Seedance
        );
        // 方舟域名本身不说明是视频模型，不能只按域名认。
        assert_eq!(
            VideoApiKind::detect("doubao-seed-2-1-pro", "https://ark.cn-beijing.volces.com/api/v3"),
            VideoApiKind::Generic
        );
    }

    #[test]
    fn seedance_text_body_uses_content_array() {
        let body = SEEDANCE
            .create_body("doubao-seedance-2-0-260128", &request("text"))
            .unwrap();
        assert_eq!(body["model"], "doubao-seedance-2-0-260128");
        assert_eq!(body["content"][0]["type"], "text");
        assert_eq!(body["content"][0]["text"], "一只猫在跑");
        assert_eq!(body["duration"], 5);
        assert_eq!(body["resolution"], "720p");
        assert!(body.get("prompt").is_none());
        assert!(body.get("seconds").is_none());
        assert!(body["content"][1].is_null());
    }

    #[test]
    fn seedance_keyframe_uses_roles_and_no_ratio() {
        let mut req = request("keyframe");
        req.image_urls = vec![
            "https://img.test/a.png".into(),
            "https://img.test/b.png".into(),
        ];
        req.aspect_ratio = Some("16:9".into());
        let body = SEEDANCE.create_body("doubao-seedance-2-0-260128", &req).unwrap();
        assert_eq!(body["content"][1]["role"], "first_frame");
        assert_eq!(body["content"][1]["image_url"]["url"], "https://img.test/a.png");
        assert_eq!(body["content"][2]["role"], "last_frame");
        assert_eq!(body["content"][2]["image_url"]["url"], "https://img.test/b.png");
        // 首帧决定比例，不传 ratio。
        assert!(body.get("ratio").is_none());
    }

    #[test]
    fn seedance_reference_uses_reference_role() {
        let mut req = request("reference");
        req.image_urls = vec!["https://img.test/a.png".into()];
        req.aspect_ratio = Some("9:16".into());
        let body = SEEDANCE.create_body("doubao-seedance-2-0-260128", &req).unwrap();
        assert_eq!(body["content"][1]["role"], "reference_image");
        assert_eq!(body["ratio"], "9:16");
    }

    #[test]
    fn seedance_urls_use_generation_tasks_path() {
        assert_eq!(
            SEEDANCE.create_url("https://ark.cn-beijing.volces.com/api/v3/"),
            "https://ark.cn-beijing.volces.com/api/v3/contents/generations/tasks"
        );
        let ids = Ids::from_created(&json!({ "id": "cgt-2026-test" }));
        assert_eq!(
            SEEDANCE.poll_urls(
                "https://ark.cn-beijing.volces.com/api/v3",
                &ids,
                "doubao-seedance-2-0-260128"
            ),
            vec!["https://ark.cn-beijing.volces.com/api/v3/contents/generations/tasks/cgt-2026-test"]
        );
    }
}
