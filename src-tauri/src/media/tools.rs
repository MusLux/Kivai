//! 图像 / 视频生成的两个内置工具。
//!
//! 对话模型**自主**决定什么时候调它们：用户说「画一张」「把这张改一下」「做个
//! 小视频」时才会用。工具本身不知道用户说了什么，也不做关键词预判——那是模型
//! 的判断，不是这里的。
//!
//! 几个和别的工具不一样的地方：
//!
//! - **默认先弹确认框**（用户 2026-10-31 定）：这是花钱的外部调用，默认让用户
//!   点头；但放行规则和别的工具一样——「完全权限」或「本轮全部允许」之后就不再问。
//! - **确定跑不成的请求在发请求之前就失败**：`ask()` 和 `run()` 都走同一份校验。
//!   通用图像接口 + 参考图、首尾帧/参考图模式却没有公网图片地址，这两种不该让
//!   用户为一个必然失败的调用点「允许」。
//! - **生成图不回灌给模型**（`offer_generated`）：纯文本对话模型收到图片输入会
//!   整轮 400，正好违背「走不通就继续对话」。
//! - 工具实例按轮构造，只有配置了对应模型时才会出现。

use crate::domain::{MediaArtifact, MediaKind, OutputKind, ToolSource};
use crate::media::runtime::MediaRuntime;
use crate::media::speech::{MAX_SPEED, MIN_SPEED, SpeechFormat};
use crate::media::storage::{self, FallbackNote, OutputDirCheck};
use crate::media::video::{self, VideoRequest};
use crate::speech::engine::SynthRequest;
use crate::speech::provider::ResolvedVoice;
use crate::tools::{OutputDraft, Tool, ToolCtx, ToolFailure, arg_str, arg_str_opt};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// 确认框里「保存到」那一行。
fn output_preview(output: &OutputDirCheck) -> String {
    match output {
        OutputDirCheck::None => "默认媒体文件夹".into(),
        OutputDirCheck::Ready { requested, .. } => requested.display().to_string(),
        OutputDirCheck::Fallback { requested, reason } => {
            format!("{}（用不了：{reason}，会落到默认位置）", requested.display())
        }
    }
}

/// 回落到默认目录之后给模型看的那段话。模型据此直接告诉用户新位置。
fn fallback_text(note: &FallbackNote, path: &Path) -> String {
    format!(
        "用户指定的目录「{}」用不了（{}），这次已经保存到默认位置：{}。\
         没有登记产出。请直接把新位置告诉用户。",
        note.requested,
        note.reason,
        path.display()
    )
}

/// 用户指定目录写成功时，把文件登记成产出。返回一句附加说明（登记失败时）。
///
/// 走到这里时路径已经在发请求之前验过权限和边界，正常不会失败；万一缓冲坏了，
/// 文件还在，用户按路径找得到——不让整个生成因为「名单没记上」变成失败。
fn offer_output(ctx: &ToolCtx<'_>, path: &Path, title: &str) -> Option<String> {
    let sink = ctx.outputs?;
    let draft = OutputDraft {
        kind: if path.is_dir() {
            OutputKind::Dir
        } else {
            OutputKind::File
        },
        title: title.to_string(),
        summary: None,
        path: path.display().to_string(),
        path_key: crate::deep::output::key_of(path),
    };
    sink.offer(draft).err().map(|e| {
        format!(
            "（产出登记没成功：{} 文件仍然在，用户可以从这个路径找到它。）",
            e.message()
        )
    })
}

/// 提示词上限。确认框要显示**全文**，所以这个数同时是「能完整展示」的上限。
/// 超了让模型自己缩短，而不是截断之后拿半截去花钱。
const MAX_IMAGE_PROMPT: usize = 4000;
const MAX_VIDEO_PROMPT: usize = 2000;

/// 按这一轮的配置拼出工具。没配的那一个不会出现——「没有图像模型就走对话模型」
/// 在结构上成立，不是靠提示词自觉。
pub fn tools(runtime: Arc<MediaRuntime>) -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    if runtime.has_image() {
        out.push(Arc::new(GenerateImage {
            runtime: runtime.clone(),
        }));
    }
    if runtime.has_video() {
        out.push(Arc::new(GenerateVideo {
            runtime: runtime.clone(),
        }));
    }
    if runtime.has_speech() {
        out.push(Arc::new(GenerateSpeech { runtime }));
    }
    out
}

pub struct GenerateImage {
    runtime: Arc<MediaRuntime>,
}

#[derive(Debug)]
struct ImagePlan {
    prompt: String,
    size: String,
    ratio: Option<String>,
    use_reference: bool,
    /// 用户指定的保存目录（已经判过权限和边界）。
    output: OutputDirCheck,
}

impl GenerateImage {
    /// 解析并校验参数。`ask()` 和 `run()` 都走它，保证「框里显示的」和
    /// 「真的发出去的」是同一次计算。
    fn plan(&self, args: &Value) -> Result<ImagePlan, ToolFailure> {
        let prompt = arg_str(args, "prompt")?;
        let len = prompt.chars().count();
        if len > MAX_IMAGE_PROMPT {
            return Err(ToolFailure::failed(format!(
                "提示词有 {len} 字，超过 {MAX_IMAGE_PROMPT} 字的上限。缩短一点再试。"
            )));
        }

        let size = arg_str_opt(args, "size").unwrap_or_else(|| "2K".to_string());
        if !matches!(size.as_str(), "1K" | "2K" | "3K" | "4K") {
            return Err(ToolFailure::failed(format!(
                "尺寸只能是 1K / 2K / 3K / 4K，现在是「{size}」。"
            )));
        }
        let ratio = arg_str_opt(args, "ratio");
        if let Some(r) = &ratio
            && !is_ratio(r)
        {
            return Err(ToolFailure::failed(format!(
                "比例要写成「宽:高」，比如 1:1、16:9，现在是「{r}」。"
            )));
        }

        let wants_reference = args
            .get("use_reference_images")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let use_reference = wants_reference && self.runtime.has_reference();
        if use_reference {
            let model = self
                .runtime
                .image_target()
                .map(|(_, m)| m)
                .unwrap_or_default();
            if !crate::media::provider::is_agnes_image(model) {
                return Err(ToolFailure::failed(format!(
                    "当前图像模型「{model}」的接口不支持参考图。把 use_reference_images \
                     设成 false 再生成，或者换一个支持图生图的接入点。"
                )));
            }
        }

        // 权限/边界在这里判：`ask()` 和 `run()` 都走同一份 plan，所以用户
        // 在确认框里看到的就是真的会发生的；拒绝也发生在花一分钱之前。
        let output = storage::check_output_dir(
            arg_str_opt(args, "output_dir").as_deref(),
            self.runtime.policy(),
        )?;

        Ok(ImagePlan {
            prompt,
            size,
            ratio,
            use_reference,
            output,
        })
    }

    fn ask_for(&self, plan: &ImagePlan) -> Result<crate::tools::confirm::Ask, ToolFailure> {
        let (label, model) = self
            .runtime
            .image_target()
            .ok_or_else(|| ToolFailure::failed("没有配置图像模型，现在不能生成图片。"))?;
        let reference = if plan.use_reference {
            format!("会带上这条消息附带的图片作为参考（共 {} 张）", self.runtime.reference_count())
        } else {
            "不使用参考图".to_string()
        };
        let preview = format!(
            "发往：「{label}」的 `{model}`\n\
             尺寸：{}\n\
             比例：{}\n\
             参考图：{reference}\n\
             保存到：{}\n\n\
             提示词：\n{}",
            plan.size,
            plan.ratio.as_deref().unwrap_or("默认（1:1）"),
            output_preview(&plan.output),
            plan.prompt,
        );
        Ok(crate::tools::confirm::Ask {
            summary: format!("它想用「{label}」的 {model} 生成一张图片并显示在聊天里。"),
            preview,
            existing: None,
            kind: crate::tools::confirm::AskKind::Media,
            grant: None,
            persist: None,
            scope: None,
        })
    }
}

#[async_trait]
impl Tool for GenerateImage {
    fn name(&self) -> &'static str {
        "kivai_generate_image"
    }

    fn group(&self) -> Option<&str> {
        Some("media")
    }

    fn group_label(&self) -> Option<&str> {
        Some("图片与媒体")
    }

    fn description(&self) -> &'static str {
        "用用户配置的图像模型生成一张图片，结果**直接显示在聊天里**，用户能看到。只有用户明确要求画图/改图/合成图片时才调用；只是聊到图片不要调。\
         参考图**只来自用户这条消息附带的图片**：上一轮生成的图不会自动成为参考图，要改它需重新附图。生成的图你看不到；不要假装看过或描述画面细节。\
         生成前先弹确认框（除非已放行），用户不同意就什么都不会发生。失败一次如实告诉用户，不要重试、不要假装成功。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "完整的画面描述，包括主体、场景、风格、光线等。上限 4000 字。"
                },
                "size": {
                    "type": "string",
                    "enum": ["1K", "2K", "3K", "4K"],
                    "description": "输出尺寸档位，默认 2K。"
                },
                "ratio": {
                    "type": "string",
                    "description": "宽高比，比如 1:1、16:9、9:16。不写用接口默认值。"
                },
                "use_reference_images": {
                    "type": "boolean",
                    "description": "是否把用户这条消息附带的图片当参考图（图生图/合成），默认 true。没有附图时自动忽略。"
                },
                "output_dir": {
                    "type": "string",
                    "description": "用户明确要求保存到某个文件夹时填那个文件夹的绝对路径；只写目录，不要写文件名。不填就放默认媒体文件夹。仅可查看权限下会被拒绝；默认权限下只能落在项目目录或工作目录里；完全权限才能写任意位置。"
                }
            },
            "required": ["prompt"]
        })
    }

    fn is_local(&self) -> bool {
        false
    }

    fn source(&self) -> ToolSource {
        ToolSource::Media
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn ask(
        &self,
        args: &Value,
        _ctx: &ToolCtx<'_>,
    ) -> Result<crate::tools::confirm::Ask, ToolFailure> {
        let plan = self.plan(args)?;
        self.ask_for(&plan)
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let plan = self.plan(args)?;
        // 目录在这里就建好并试写；失败不拦生成，按回落走。
        let prepared = storage::prepare_output(&plan.output);
        let title = storage::title_from(&plan.prompt, "生成图片");
        let generated = self
            .runtime
            .generate_image(
                plan.prompt.clone(),
                plan.size.clone(),
                plan.ratio,
                plan.use_reference,
                &ctx.cancel,
            )
            .await?;
        let remote = generated.remote_url.clone();
        let (saved, note) = storage::save_image_files(
            self.runtime.configured_root(),
            self.runtime.fallback_root(),
            self.runtime.session_id(),
            &generated.image,
            &prepared,
            Some(&title),
        )?;
        let saved_path = saved.path.clone();
        let external = saved.external;
        let mut image = generated.image;
        image.files = Some(saved);
        // 只显示、不回灌：`offer_generated` 进的是 agent 的 `generated` 列表，
        // 不会变成发给模型的图片消息。
        ctx.images.offer_generated(image)?;
        // 图片本体走 `message_images` 内联显示；这里只给工具行留一个文件路径，
        // 让界面能在资源管理器里定位它。
        if let Some(sink) = ctx.media {
            sink.artifact(MediaArtifact {
                kind: MediaKind::Image,
                path: saved_path.display().to_string(),
                label: format!("图片（{}）", plan.size),
                external,
                title: external.then(|| title.clone()),
                deliver: true,
            });
        }

        if external {
            let mut text = format!(
                "已生成一张图片并显示在聊天里（尺寸 {}），文件在：{}。用户能看到这张图，\
                 你看不到它本身；不要假装看过或描述画面细节。",
                plan.size,
                saved_path.display()
            );
            if plan.use_reference {
                text.push_str("这次用了用户这条消息附带的图片作为参考。");
            }
            if let Some(warning) = offer_output(ctx, &saved_path, &title) {
                text.push_str(&warning);
            }
            if let Some(url) = remote {
                text.push_str(&format!(
                    "\n图像服务商给的地址（可能很快过期；要做视频可以立刻交给 kivai_generate_video）：{url}"
                ));
            }
            return Ok(text);
        }

        if let Some(note) = &note {
            return Ok(format!(
                "{} 用户仍然能在聊天里看到这张图。",
                fallback_text(note, &saved_path)
            ));
        }

        let mut text = format!(
            "已生成一张图片并显示在聊天里（尺寸 {}）。用户能看到这张图，你看不到它本身；\
             不要假装看过或描述画面细节。",
            plan.size
        );
        if plan.use_reference {
            text.push_str("这次用了用户这条消息附带的图片作为参考。");
        }
        if let Some(url) = remote {
            text.push_str(&format!(
                "\n图像服务商给的地址（可能很快过期；要做视频可以立刻交给 kivai_generate_video）：{url}"
            ));
        }
        Ok(text)
    }
}

pub struct GenerateVideo {
    runtime: Arc<MediaRuntime>,
}

struct VideoPlan {
    req: VideoRequest,
    output: OutputDirCheck,
    /// 模型显式标记的交付物；中间试拍/重试不标，界面只展示标了的。
    deliver: bool,
}

impl GenerateVideo {
    fn plan(&self, args: &Value) -> Result<VideoPlan, ToolFailure> {
        let prompt = arg_str(args, "prompt")?;
        let len = prompt.chars().count();
        if len > MAX_VIDEO_PROMPT {
            return Err(ToolFailure::failed(format!(
                "提示词有 {len} 字，超过 {MAX_VIDEO_PROMPT} 字的上限。缩短一点再试。"
            )));
        }
        let mode = arg_str_opt(args, "mode").unwrap_or_else(|| "text".to_string());
        if !matches!(mode.as_str(), "text" | "keyframe" | "reference") {
            return Err(ToolFailure::failed(format!(
                "模式只能是 text / keyframe / reference，现在是「{mode}」。"
            )));
        }
        let seconds = args
            .get("seconds")
            .and_then(Value::as_u64)
            .map(|n| n as u32)
            .unwrap_or(5);
        let size = arg_str_opt(args, "size").unwrap_or_else(|| "720P".to_string());
        let aspect_ratio = arg_str_opt(args, "aspect_ratio");
        let image_urls = args
            .get("image_urls")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let req = VideoRequest {
            prompt,
            mode,
            seconds,
            size,
            aspect_ratio,
            image_urls,
        };
        let model = self
            .runtime
            .video_target()
            .map(|(_, m)| m)
            .ok_or_else(|| ToolFailure::failed("没有配置视频模型，现在不能生成视频。"))?;
        // 不按模型名挑服务商：视频走通用的异步任务接口，能不能跑由服务商决定。
        // 同一份校验函数：框里能通过的请求，`create_body` 一定能拼出来。
        video::create_body(model, &req)?;
        let output = storage::check_output_dir(
            arg_str_opt(args, "output_dir").as_deref(),
            self.runtime.policy(),
        )?;
        let deliver = args.get("deliver").and_then(Value::as_bool).unwrap_or(false);
        Ok(VideoPlan {
            req,
            output,
            deliver,
        })
    }

    fn ask_for(&self, plan: &VideoPlan) -> Result<crate::tools::confirm::Ask, ToolFailure> {
        let req = &plan.req;
        let (label, model) = self
            .runtime
            .video_target()
            .ok_or_else(|| ToolFailure::failed("没有配置视频模型，现在不能生成视频。"))?;
        let mode = match req.mode.as_str() {
            "keyframe" => "首尾帧",
            "reference" => "参考图",
            _ => "文本生视频",
        };
        let images = if req.image_urls.is_empty() {
            "无".to_string()
        } else {
            req.image_urls.join("\n")
        };
        // keyframe 模式下 aspect_ratio 不会发出去（服务商只认首帧图片的宽高比），
        // 确认框里直说，别让用户以为比例能单独设。
        let ratio = if req.mode == "keyframe" {
            "跟随首帧图片（该模式不能单独设置）".to_string()
        } else {
            req.aspect_ratio.as_deref().unwrap_or("默认").to_string()
        };
        let preview = format!(
            "发往：「{label}」的 `{model}`\n\
             模式：{mode}\n\
             时长：{} 秒\n\
             尺寸：{}\n\
             比例：{}\n\
             保存到：{}\n\
             图片地址（公网）：\n{images}\n\n\
             提示词：\n{}",
            req.seconds,
            req.size,
            ratio,
            output_preview(&plan.output),
            req.prompt,
        );
        Ok(crate::tools::confirm::Ask {
            summary: format!(
                "它想用「{label}」的 {model} 生成一段 {} 秒的视频。视频可能要等几分钟。",
                req.seconds
            ),
            preview,
            existing: None,
            kind: crate::tools::confirm::AskKind::Media,
            grant: None,
            persist: None,
            scope: None,
        })
    }
}

#[async_trait]
impl Tool for GenerateVideo {
    fn name(&self) -> &'static str {
        "kivai_generate_video"
    }

    fn group(&self) -> Option<&str> {
        Some("media")
    }

    fn group_label(&self) -> Option<&str> {
        Some("图片与媒体")
    }

    fn description(&self) -> &'static str {
        "用用户配置的视频模型生成一段 4–12 秒的视频并落盘。只有用户明确要求做视频时才调用。\
         用 `deliver` 标记成品：试跑、重试、被否掉的中间稿不标；本轮真正交付的标 true，多个候选每个都标。标 true 会登记为产出，显示在聊天结果区和产出列表；没标的只留工具记录。\
         视频素材（首帧/尾帧/参考图）**只接受公网 https 图片地址**——本机附件和本地路径传不进去，可先用图像工具生成拿远程地址，或让用户放到公网图床。\
         keyframe 模式下**不要传 aspect_ratio**：宽高比只能跟随首帧，服务商收到会直接拒绝。\
         生成可能要几分钟，默认先弹确认框（除非已放行）。失败一次如实告诉用户，不要重试、不要假装成功。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "视频内容描述，上限 2000 字。"
                },
                "mode": {
                    "type": "string",
                    "enum": ["text", "keyframe", "reference"],
                    "description": "text=纯文本生成；keyframe=用 image_urls 的前两张作首帧/尾帧；reference=把 image_urls 当参考图。默认 text。"
                },
                "seconds": {
                    "type": "integer",
                    "minimum": 4,
                    "maximum": 12,
                    "description": "时长（秒），4–12，默认 5。"
                },
                "size": {
                    "type": "string",
                    "description": "分辨率档位，默认 720P。"
                },
                "aspect_ratio": {
                    "type": "string",
                    "description": "宽高比，比如 16:9、9:16。不写用接口默认值。keyframe 模式不能设置（跟随首帧图片），传了也会被忽略。"
                },
                "image_urls": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "公网 https 图片地址。keyframe 最多两张（首帧、尾帧）；reference 可以多张；text 模式不要给。"
                },
                "output_dir": {
                    "type": "string",
                    "description": "用户明确要求保存到某个文件夹时填那个文件夹的绝对路径；只写目录，不要写文件名。不填就放默认媒体文件夹。仅可查看权限下会被拒绝；默认权限下只能落在项目目录或工作目录里；完全权限才能写任意位置。"
                },
                "deliver": {
                    "type": "boolean",
                    "description": "这条视频是不是给用户看的成品。中间试拍、重试、废稿不给（默认 false）；本轮真正交付的标 true，多个候选就每个都标。标了 true 的会登记为产出并显示在聊天结果区和产出列表；没标的只留在工具记录里。"
                }
            },
            "required": ["prompt"]
        })
    }

    fn is_local(&self) -> bool {
        false
    }

    fn source(&self) -> ToolSource {
        ToolSource::Media
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn ask(
        &self,
        args: &Value,
        _ctx: &ToolCtx<'_>,
    ) -> Result<crate::tools::confirm::Ask, ToolFailure> {
        let req = self.plan(args)?;
        self.ask_for(&req)
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let plan = self.plan(args)?;
        let seconds = plan.req.seconds;
        let deliver = plan.deliver;
        let title = storage::title_from(&plan.req.prompt, "生成视频");
        let prepared = storage::prepare_output(&plan.output);
        let progress = |p: Option<u32>, note: &str| {
            if let Some(sink) = ctx.media {
                sink.progress(p, note);
            }
        };
        let saved = self
            .runtime
            .generate_video(plan.req, &prepared, &ctx.cancel, &progress)
            .await?;

        let path = saved.path.display().to_string();
        if let Some(sink) = ctx.media {
            sink.artifact(MediaArtifact {
                kind: MediaKind::Video,
                path: path.clone(),
                label: format!("视频（{seconds} 秒）"),
                external: saved.external,
                title: saved.external.then(|| title.clone()),
                deliver,
            });
        }
        let shown = if deliver {
            "它已标记为交付物，会登记为产出并显示在聊天结果区和产出列表。"
        } else {
            "它没有标记为交付物，只留在工具记录里，不会出现在聊天结果区。"
        };
        let mut text = format!(
            "视频已生成并保存到：{path}（{}）。{shown}你看不到视频内容本身，不要描述画面细节。",
            crate::tools::human_size(saved.bytes)
        );
        if deliver {
            if let Some(warning) = offer_output(ctx, &saved.path, &title) {
                text.push_str(&warning);
            }
        }
        if !saved.external {
            if let Some(note) = &saved.note {
                text = format!("{} 用户仍然可以在聊天里打开它。", fallback_text(note, &saved.path));
            }
        }
        Ok(text)
    }
}

pub struct GenerateSpeech {
    runtime: Arc<MediaRuntime>,
}

#[derive(Debug)]
struct SpeechPlan {
    text: String,
    /// 解析好的有效提供方 + 音色；确认框、执行、结果文案都以它为准。
    target: ResolvedVoice,
    format: SpeechFormat,
    /// 解析提示和格式降级说明（缺省音色回退、固定角色与当前提供方不同等）。
    warnings: Vec<String>,
    speed: Option<f32>,
    output: OutputDirCheck,
    /// 模型显式标记的交付物；中间试音/重试不标，界面只展示标了的。
    deliver: bool,
}

fn speech_voice_display(target: &ResolvedVoice) -> String {
    match (&target.role, &target.voice_label) {
        (Some(role), Some(label)) => {
            format!("角色「{role}」 · 音色「{label}」（`{}`）", target.voice)
        }
        (Some(role), None) => format!("角色「{role}」（`{}`）", target.voice),
        (None, Some(label)) => format!("「{label}」（`{}`）", target.voice),
        (None, None) => format!("`{}`", target.voice),
    }
}

fn speech_provider_display(target: &ResolvedVoice) -> String {
    if target.target.trim().is_empty() || target.target == target.provider_name {
        target.provider_name.clone()
    } else {
        format!("{}（{}）", target.provider_name, target.target)
    }
}

impl GenerateSpeech {
    fn plan(&self, args: &Value) -> Result<SpeechPlan, ToolFailure> {
        let text = arg_str(args, "text")?;
        let text = text.trim();
        if text.is_empty() {
            return Err(ToolFailure::failed("要合成的文本是空的。"));
        }

        let hub = self.runtime.speech_hub().ok_or_else(|| {
            ToolFailure::failed(
                "配音当前不可用：没有配置云端配音模型，也没有可用的本地配音插件。\
                 请到「设置 → AI模型 → 配音」里配置。",
            )
        })?;
        let provider_arg = arg_str_opt(args, "provider");
        let role_arg = arg_str_opt(args, "role");
        let voice_arg = arg_str_opt(args, "voice");
        // 三项都不传 = 用设置里的当前音色；传了任意一项就按显式选择解析。
        // 本地/云端一次只走一个提供方，多角色合成请按角色分别调用。
        let target = hub
            .resolve_selection(
                provider_arg.as_deref(),
                role_arg.as_deref(),
                voice_arg.as_deref(),
            )
            .map_err(ToolFailure::failed)?;

        let limit = target.max_chars;
        let chars = text.chars().count();
        if chars > limit {
            return Err(ToolFailure::failed(format!(
                "文本有 {chars} 字，超过「{}」单次 {limit} 字的上限。请分成多段分别调用，\
                 每次不超过 {limit} 字；Kivai 不会自动拼接。",
                target.provider_name
            )));
        }

        let format_raw = arg_str_opt(args, "response_format").unwrap_or_else(|| "mp3".into());
        let requested = SpeechFormat::parse(&format_raw).ok_or_else(|| {
            ToolFailure::failed(format!(
                "音频格式只能是 mp3 / wav，现在是「{format_raw}」。"
            ))
        })?;
        let (format, wav_note) = target.resolve_format(requested);
        let warnings = target.warnings_with(wav_note);

        let speed = match args.get("speed") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let raw = v
                    .as_f64()
                    .ok_or_else(|| ToolFailure::failed("语速必须是数字（0.25–4.0）。"))?;
                let speed = raw as f32;
                if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
                    return Err(ToolFailure::failed(format!(
                        "语速必须在 {MIN_SPEED}–{MAX_SPEED} 之间，现在是 {raw}。"
                    )));
                }
                Some(speed)
            }
        };
        if speed.is_some() && !target.speed_supported {
            return Err(ToolFailure::failed(format!(
                "「{}」不支持语速（speed），去掉 speed 再调用。",
                target.provider_name
            )));
        }

        let output = storage::check_output_dir(
            arg_str_opt(args, "output_dir").as_deref(),
            self.runtime.policy(),
        )?;
        let deliver = args.get("deliver").and_then(Value::as_bool).unwrap_or(false);

        Ok(SpeechPlan {
            text: text.to_string(),
            target,
            format,
            warnings,
            speed,
            output,
            deliver,
        })
    }

    fn ask_for(&self, plan: &SpeechPlan) -> Result<crate::tools::confirm::Ask, ToolFailure> {
        let chars = plan.text.chars().count();
        let speed = plan
            .speed
            .map(|s| s.to_string())
            .unwrap_or_else(|| "默认".to_string());
        let warnings = if plan.warnings.is_empty() {
            String::new()
        } else {
            format!("\n注意：{}", plan.warnings.join("；"))
        };
        let voice_display = speech_voice_display(&plan.target);
        let provider_display = speech_provider_display(&plan.target);
        // 确认框显示全文：用户花钱之前要看到确切会念什么。
        let preview = format!(
            "提供方：{provider_display}\n\
             音色：{voice_display}\n\
             来源：{}\n\
             格式：{}\n\
             语速：{speed}\n\
             字数：{chars}{warnings}\n\
             保存到：{}\n\n\
             要念的内容：\n{}",
            plan.target.source_label,
            plan.format.label(),
            output_preview(&plan.output),
            plan.text,
        );
        Ok(crate::tools::confirm::Ask {
            summary: format!(
                "它想用「{}」生成一段配音（{chars} 字，{voice_display}）。",
                plan.target.provider_name
            ),
            preview,
            existing: None,
            kind: crate::tools::confirm::AskKind::Media,
            grant: None,
            persist: None,
            scope: None,
        })
    }

    /// 云端到真正合成时才拒绝音色（比如把角色名当 voice 传过去），
    /// 这时把按提供方分组的角色/音色清单附在报错后，模型和用户都知道该换成什么。
    fn explain_speech_failure(&self, failure: ToolFailure) -> ToolFailure {
        let message = failure.message().to_string();
        let lower = message.to_ascii_lowercase();
        let voice_related = message.contains("音色")
            || lower.contains("voice")
            || lower.contains("bad request")
            || message.contains("400");
        if !voice_related || message.contains("可用的配音角色/音色") {
            return failure;
        }
        let Some(hub) = self.runtime.speech_hub() else {
            return failure;
        };
        ToolFailure::failed(format!("{message}\n{}", hub.catalog_hint()))
    }
}

#[async_trait]
impl Tool for GenerateSpeech {
    fn name(&self) -> &'static str {
        "kivai_generate_speech"
    }

    fn group(&self) -> Option<&str> {
        Some("media")
    }

    fn group_label(&self) -> Option<&str> {
        Some("图片与媒体")
    }

    fn description(&self) -> &'static str {
        "用配音（TTS）提供方把文字合成为语音并落盘。只有用户明确要求配音/朗读/语音合成时才调用；只是聊到声音不要调。\
         用 `deliver` 标记给用户看的成品：试音、试跑、重试、被否掉的中间稿一律不标；本轮真正交付的音频才标 true，多个候选每个都标。标了 true 会登记为产出，显示在聊天结果区和产出列表；没标的只留在工具记录里。\
         提供方可以是云端配音模型或本地配音插件，可同时存在；一次只走一个提供方，多角色配音时按角色分别调用，云端和本地音色可混用。\
         三个可选项：role 用「其他」里保存的角色名（全局唯一，按名字匹配）；provider 直接指定提供方（用它的默认音色，云端没默认音色时要补 voice）；voice 只填音色 id 或云端音色参数，不要把角色名填进 voice。只给 voice 时按当前音色所在提供方解析（当前音色固定到角色时按该角色所属提供方），本地音色必须在插件清单里。都不传就用设置里的当前音色；传了任意一项就不再使用当前音色。传错或角色不存在时，结果会按提供方列出可用的角色和音色，照着重新调用即可。\
         每次上限：云端 OpenAI 兼容 2000 字、百炼 / Token Plan 原生 600 字、本地 2000 字；超了要分段分别调用（不会自动拼接）。本地插件只输出 WAV；百炼旧 TTS 也只能出 WAV、不支持语速，Qwen-Audio TTS 支持 mp3/wav 和 0.5–2.0 语速。合成好的音频用户能听，你不能直接听；不要假装听过或描述声音细节。生成前会先弹确认框（除非已放行），用户不同意就什么都不会发生。失败一次就如实告诉用户，不要重试、不要假装成功。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "要合成配音的文本，上限 2000 字（百炼原生接口 600 字）；超了请分段。"
                },
                "role": {
                    "type": "string",
                    "description": "「其他」里保存的角色名（如 旁白、女主、小红、龙安灵心）。角色名填这里，不要填进 voice。角色名在所有配音提供方里全局唯一，按名字直接匹配；省略时用当前音色或看 provider / voice；和冲突的 voice 一起传会被拒绝。"
                },
                "provider": {
                    "type": "string",
                    "description": "提供方名称或扩展 id（云端配音 / 本地配音插件名），可用「其他」里的 role 或直接填；只填 provider 用它的默认音色（云端没有默认音色时还要填 voice）。"
                },
                "voice": {
                    "type": "string",
                    "description": "音色 id 或云端音色参数（如 Cherry、default、longanlingxin），不是「其他」里的角色名；角色名请用 role。省略时用当前音色或提供方默认音色；只传 voice 按当前音色实际所在的提供方解析，本地音色必须在插件清单里，云端允许直接填 voice 参数。不确定有哪些就省略 role / provider 一起查，传错时结果会给出按提供方分组的清单。"
                },
                "response_format": {
                    "type": "string",
                    "enum": ["mp3", "wav"],
                    "description": "音频格式，默认 mp3；本地配音插件和百炼旧 TTS 接口固定返回 WAV，Qwen-Audio TTS 按请求返回 mp3/wav。"
                },
                "speed": {
                    "type": "number",
                    "minimum": MIN_SPEED,
                    "maximum": MAX_SPEED,
                    "description": "语速，0.25–4.0。不写用提供方默认值；百炼旧 TTS 接口不支持，Qwen-Audio TTS 只接受 0.5–2.0。"
                },
                "output_dir": {
                    "type": "string",
                    "description": "用户明确要求保存到某个文件夹时填那个文件夹的绝对路径；只写目录，不要写文件名。不填就放默认媒体文件夹。仅可查看权限下会被拒绝；默认权限下只能落在项目目录或工作目录里；完全权限才能写任意位置。"
                },
                "deliver": {
                    "type": "boolean",
                    "description": "这条音频是不是给用户看的成品。试音、试跑、重试、废稿不给（默认 false）；本轮真正交付的标 true，多个候选就每个都标。标了 true 的会登记为产出并显示在聊天结果区和产出列表；没标的只留在工具记录里。"
                }
            },
            "required": ["text"]
        })
    }

    fn is_local(&self) -> bool {
        false
    }

    fn source(&self) -> ToolSource {
        ToolSource::Media
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn ask(
        &self,
        args: &Value,
        _ctx: &ToolCtx<'_>,
    ) -> Result<crate::tools::confirm::Ask, ToolFailure> {
        let plan = self.plan(args)?;
        self.ask_for(&plan)
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let plan = self.plan(args)?;
        let chars = plan.text.chars().count();
        let deliver = plan.deliver;
        let title = storage::title_from(&plan.text, "生成配音");
        let prepared = storage::prepare_output(&plan.output);
        let saved = self
            .runtime
            .generate_speech(
                &plan.target,
                SynthRequest {
                    text: plan.text,
                    voice: plan.target.voice.clone(),
                    format: plan.format,
                    speed: plan.speed,
                },
                &prepared,
                &ctx.cancel,
            )
            .await
            .map_err(|failure| self.explain_speech_failure(failure))?;

        let path = saved.path.display().to_string();
        if let Some(sink) = ctx.media {
            sink.artifact(MediaArtifact {
                kind: MediaKind::Speech,
                path: path.clone(),
                label: format!("配音（{chars} 字）"),
                external: saved.external,
                title: saved.external.then(|| title.clone()),
                deliver,
            });
        }
        let mut warnings = plan.warnings.clone();
        for warning in &saved.warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }
        let rate = if saved.sample_rate > 0 {
            format!("，{} Hz", saved.sample_rate)
        } else {
            String::new()
        };
        let shown = if deliver {
            "它已标记为交付物，会登记为产出并显示在聊天结果区和产出列表。"
        } else {
            "它没有标记为交付物，只留在工具记录里，不会出现在聊天结果区。"
        };
        let mut text = format!(
            "配音已生成并保存到：{path}（{}，{}{rate}，{} 字，提供方 {}，音色 {}）。{shown}你不能直接听音频本身（有转写工具时可先转写），不要描述声音细节，也不要假装确认过效果。",
            crate::tools::human_size(saved.bytes),
            saved.format.label(),
            chars,
            speech_provider_display(&plan.target),
            speech_voice_display(&plan.target),
        );
        if !warnings.is_empty() {
            text.push_str(&format!("\n注意：{}", warnings.join("；")));
        }
        if deliver {
            if let Some(warning) = offer_output(ctx, &saved.path, &title) {
                text.push_str(&warning);
            }
        }
        if !saved.external {
            if let Some(note) = &saved.note {
                text = format!("{} 用户仍然可以在聊天里播放它。", fallback_text(note, &saved.path));
            }
        }
        Ok(text)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::EndpointKind;
    use crate::media::settings::{AsrProtocol, ResolvedMedia, SpeechProfile};
    use crate::media::speech::{DASHSCOPE_MAX_SPEECH_CHARS, MAX_SPEECH_CHARS};
    use crate::media::storage::MediaPolicy;
    use crate::media::video_api::VideoApiKind;
    use crate::speech::config::{CurrentVoice, SavedVoice, SpeechConfig};
    use crate::speech::provider::{
        HubProvider, SpeechBackend, SpeechProviderStatus, TtsVoiceInfo,
    };
    use crate::speech::registry::{cloud_provider, hub_from_providers};
    use std::path::PathBuf;

    fn media(model: &str) -> ResolvedMedia {
        ResolvedMedia {
            base_url: "https://api.test/v1".into(),
            api_key: String::new(),
            model: model.into(),
            endpoint_label: "测试接入点".into(),
            endpoint_kind: EndpointKind::Cloud,
            asr_protocol: AsrProtocol::Auto,
            video_api: VideoApiKind::detect(model, "https://api.test/v1"),
        }
    }

    fn runtime(model: &str, with_reference: bool) -> Arc<MediaRuntime> {
        Arc::new(MediaRuntime::new(
            reqwest::Client::new(),
            "session",
            PathBuf::from("media"),
            PathBuf::from("media"),
            MediaPolicy::default(),
            Some(media(model)),
            Some(media("agnes-video-v2.0")),
            None,
            if with_reference {
                vec![crate::capture::CapturedImage {
                    source: crate::capture::ImageSource::UserAttachment,
                    caption: "测试图".into(),
                    mime: "image/png",
                    width: 1,
                    height: 1,
                    bytes: vec![1],
                    original: None,
                    thumb: vec![],
                    files: None,
                }]
            } else {
                Vec::new()
            },
        ))
    }

    #[test]
    fn image_plan_defaults_and_validates() {
        let tool = GenerateImage {
            runtime: runtime("agnes-image-2.1-flash", false),
        };
        let plan = tool.plan(&json!({ "prompt": "一只猫" })).unwrap();
        assert_eq!(plan.size, "2K");
        assert!(plan.ratio.is_none());
        assert!(!plan.use_reference);

        assert!(tool.plan(&json!({ "prompt": "" })).is_err());
        assert!(tool.plan(&json!({ "prompt": "x", "size": "8K" })).is_err());
        assert!(tool.plan(&json!({ "prompt": "x", "ratio": "wide" })).is_err());
        assert!(
            tool.plan(&json!({ "prompt": "字".repeat(MAX_IMAGE_PROMPT + 1) }))
                .is_err()
        );
    }

    #[test]
    fn generic_image_with_reference_fails_before_asking() {
        let tool = GenerateImage {
            runtime: runtime("dall-e-3", true),
        };
        // `plan` 正是 `ask`/`run` 在弹框或发请求前走的那一步：这里失败 = 不会弹出框。
        let err = tool.plan(&json!({ "prompt": "改成水彩" })).unwrap_err();
        assert!(err.message().contains("不支持参考图"), "{err}");
    }

    #[test]
    fn agnes_image_with_reference_is_allowed() {
        let tool = GenerateImage {
            runtime: runtime("agnes-image-2.1-flash", true),
        };
        let plan = tool.plan(&json!({ "prompt": "改成水彩" })).unwrap();
        assert!(plan.use_reference);
        let ask = tool.ask_for(&plan).unwrap();
        assert_eq!(ask.kind, crate::tools::confirm::AskKind::Media);
        assert!(ask.preview.contains("改成水彩"));
        assert!(ask.preview.contains("测试接入点"));
        assert!(ask.grant.is_none() && ask.persist.is_none());
    }

    #[test]
    fn video_plan_validates_shapes() {
        let tool = GenerateVideo {
            runtime: runtime("agnes-image-2.1-flash", false),
        };
        assert!(!tool
            .plan(&json!({ "prompt": "一只猫" }))
            .unwrap()
            .deliver);
        assert!(tool
            .plan(&json!({ "prompt": "一只猫", "deliver": true }))
            .unwrap()
            .deliver);
        // 不是布尔值就按没标处理，不因为一个坏字段整次失败。
        assert!(!tool
            .plan(&json!({ "prompt": "一只猫", "deliver": "yes" }))
            .unwrap()
            .deliver);
        assert!(tool.plan(&json!({ "prompt": "x", "seconds": 2 })).is_err());
        assert!(
            tool.plan(&json!({ "prompt": "x", "mode": "keyframe" }))
                .is_err(),
            "首尾帧模式没有图片地址必须直接失败"
        );
        assert!(
            tool.plan(&json!({
                "prompt": "x",
                "mode": "reference",
                "image_urls": ["http://img.test/a.png"]
            }))
            .is_err()
        );
    }

    #[test]
    fn video_plan_accepts_other_providers() {
        // 视频接口不绑定服务商：非 Agnes 的模型同样能走到提交，由服务商决定成败。
        let rt = Arc::new(MediaRuntime::new(
            reqwest::Client::new(),
            "session",
            PathBuf::from("media"),
            PathBuf::from("media"),
            MediaPolicy::default(),
            None,
            Some(media("veo-3")),
            None,
            Vec::new(),
        ));
        let tool = GenerateVideo { runtime: rt };
        let plan = tool.plan(&json!({ "prompt": "一只猫" })).unwrap();
        assert_eq!(plan.req.prompt, "一只猫");
        assert!(tool.ask_for(&plan).is_ok());
    }

    #[test]
    fn video_ask_shows_everything() {
        let tool = GenerateVideo {
            runtime: runtime("agnes-image-2.1-flash", false),
        };
        let req = tool
            .plan(&json!({
                "prompt": "一只猫在跑",
                "mode": "keyframe",
                "seconds": 6,
                "image_urls": ["https://img.test/a.png"]
            }))
            .unwrap();
        let ask = tool.ask_for(&req).unwrap();
        assert!(ask.summary.contains("6 秒"));
        assert!(ask.preview.contains("一只猫在跑"));
        assert!(ask.preview.contains("https://img.test/a.png"));
        assert_eq!(ask.kind, crate::tools::confirm::AskKind::Media);
    }

    fn saved(provider: &str, label: &str, voice: &str) -> SavedVoice {
        SavedVoice {
            id: format!("{provider}-{label}-{voice}"),
            provider: provider.into(),
            label: label.into(),
            voice: voice.into(),
        }
    }

    fn cloud_profile(protocol: AsrProtocol, base_url: &str) -> SpeechProfile {
        let mut model = media("tts-1");
        model.base_url = base_url.into();
        SpeechProfile {
            media: model,
            protocol,
        }
    }

    fn local_provider() -> HubProvider {
        let voices = vec![TtsVoiceInfo {
            id: "default".into(),
            label: "默认".into(),
            default: true,
            cloned: false,
        }];
        HubProvider {
            status: SpeechProviderStatus {
                id: "kivai_tts_matcha".into(),
                kind: "localPlugin".into(),
                name: "本地配音（Matcha）".into(),
                detail: None,
                endpoint_kind: None,
                extension_id: Some("kivai_tts_matcha".into()),
                available: true,
                reason: String::new(),
                active: false,
                voices: voices.clone(),
                voice_clone: false,
                supports_speed: true,
                max_chars: MAX_SPEECH_CHARS,
                output_format: "WAV".into(),
            },
            backend: SpeechBackend::Local {
                key: "kivai_tts_matcha-test".into(),
                spec: crate::deep::extension::manifest::TtsSpec::Matcha(Box::new(
                    crate::deep::extension::manifest::MatchaTts {
                        voices: vec![crate::deep::extension::manifest::TtsVoice {
                            id: "default".into(),
                            label: "默认".into(),
                            default: true,
                            reference_audio: None,
                        }],
                        model: "model.onnx".into(),
                        vocoder: "vocoder.onnx".into(),
                        lexicon: "lexicon.txt".into(),
                        tokens: "tokens.txt".into(),
                        sample_rate: 16000,
                        hop_length: 256,
                        mel_bins: 80,
                        sha256: Default::default(),
                    },
                )),
                root: PathBuf::from("."),
            },
        }
    }

    fn speech_hub(
        protocol: AsrProtocol,
        base_url: &str,
        provider: Option<&str>,
        current: CurrentVoice,
        saved: Vec<SavedVoice>,
        local: bool,
    ) -> Arc<crate::speech::registry::SpeechHub> {
        let (cloud, _) = cloud_provider(Ok(cloud_profile(protocol, base_url)));
        let mut providers = vec![cloud];
        if local {
            providers.push(local_provider());
        }
        let cfg = SpeechConfig {
            version: 2,
            provider: provider.map(str::to_string),
            current,
            saved,
        };
        hub_from_providers(
            reqwest::Client::new(),
            Arc::new(crate::speech::SpeechManager::default()),
            providers,
            cfg,
        )
        .unwrap()
    }

    fn speech_runtime_with(
        protocol: AsrProtocol,
        base_url: &str,
        provider: Option<&str>,
        current: CurrentVoice,
        saved: Vec<SavedVoice>,
        local: bool,
    ) -> Arc<MediaRuntime> {
        Arc::new(MediaRuntime::new(
            reqwest::Client::new(),
            "session",
            PathBuf::from("media"),
            PathBuf::from("media"),
            MediaPolicy::default(),
            None,
            None,
            Some(speech_hub(protocol, base_url, provider, current, saved, local)),
            Vec::new(),
        ))
    }

    fn speech_runtime_at(protocol: AsrProtocol, base_url: &str, default_voice: Option<&str>) -> Arc<MediaRuntime> {
        speech_runtime_with(
            protocol,
            base_url,
            Some("cloud"),
            CurrentVoice::Auto {
                voice: default_voice.map(str::to_string),
            },
            Vec::new(),
            false,
        )
    }

    fn speech_runtime(default_voice: Option<&str>) -> Arc<MediaRuntime> {
        speech_runtime_at(AsrProtocol::Auto, "https://api.test/v1", default_voice)
    }

    #[test]
    fn only_speech_configuration_still_exposes_its_tool() {
        let rt = speech_runtime(None);
        assert!(rt.has_any());
        let tools = tools(rt);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "kivai_generate_speech");
    }

    #[test]
    fn speech_plan_defaults_and_resolves_voice() {
        let entries = vec![saved("cloud", "晓晓", "zh-CN-Xiaoxiao")];
        let fixed = CurrentVoice::Saved {
            entry_id: "cloud-晓晓-zh-CN-Xiaoxiao".into(),
        };
        let tool = GenerateSpeech {
            runtime: speech_runtime_with(
                AsrProtocol::Auto,
                "https://api.test/v1",
                Some("cloud"),
                fixed,
                entries.clone(),
                false,
            ),
        };
        let plan = tool.plan(&json!({ "text": "你好" })).unwrap();
        assert_eq!(plan.target.voice, "zh-CN-Xiaoxiao");
        assert_eq!(plan.target.role.as_deref(), Some("晓晓"));
        assert_eq!(plan.format, SpeechFormat::Mp3);
        assert!(plan.speed.is_none());

        // 传角色名也能解析成 voice 参数；格式和语速按参数走。
        let plan = tool
            .plan(&json!({ "text": "你好", "voice": "晓晓", "response_format": "wav", "speed": 1.5 }))
            .unwrap();
        assert_eq!(plan.target.voice, "zh-CN-Xiaoxiao");
        assert_eq!(plan.format, SpeechFormat::Wav);
        assert_eq!(plan.speed, Some(1.5));

        // 云端允许直接填清单外的 voice 参数，由服务商最终校验；
        // 角色名跨提供方误填在别处测（见下面两个用例）。
        let plan = tool
            .plan(&json!({ "text": "你好", "voice": "不存在" }))
            .unwrap();
        assert_eq!(plan.target.voice, "不存在");
    }

    #[test]
    fn speech_plan_rejects_bad_text_format_and_speed() {
        let tool = GenerateSpeech {
            runtime: speech_runtime(Some("alloy")),
        };
        assert!(tool.plan(&json!({ "text": "  " })).is_err());
        assert!(
            tool.plan(&json!({ "text": "字".repeat(MAX_SPEECH_CHARS + 1) }))
                .is_err()
        );
        assert!(
            tool.plan(&json!({ "text": "x", "response_format": "ogg" }))
                .is_err()
        );
        assert!(tool.plan(&json!({ "text": "x", "speed": 0.1 })).is_err());
        assert!(tool.plan(&json!({ "text": "x", "speed": "快一点" })).is_err());
        assert!(tool.plan(&json!({ "text": "x", "speed": MAX_SPEED })).is_ok());
    }

    /// 百炼原生：默认的 mp3 静默改成 WAV，600 字上限生效，语速明确拒绝。
    #[test]
    fn dashscope_speech_plan_follows_the_native_limits() {
        let tool = GenerateSpeech {
            runtime: speech_runtime_at(
                AsrProtocol::DashScope,
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Some("Cherry"),
            ),
        };

        let plan = tool.plan(&json!({ "text": "你好" })).unwrap();
        assert_eq!(plan.format, SpeechFormat::Wav);

        let ok = "字".repeat(DASHSCOPE_MAX_SPEECH_CHARS);
        assert!(tool.plan(&json!({ "text": ok })).is_ok());
        let too_long = "字".repeat(DASHSCOPE_MAX_SPEECH_CHARS + 1);
        let err = tool.plan(&json!({ "text": too_long })).unwrap_err();
        assert!(err.message().contains("600"), "{err}");

        let err = tool
            .plan(&json!({ "text": "你好", "speed": 1.5 }))
            .unwrap_err();
        assert!(err.message().contains("不支持语速"), "{err}");
    }

    /// `Auto` 按域名认百炼：填的是兼容模式地址也应走原生。
    #[test]
    fn auto_protocol_detects_dashscope_from_the_host() {
        let tool = GenerateSpeech {
            runtime: speech_runtime_at(
                AsrProtocol::Auto,
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Some("Cherry"),
            ),
        };
        let plan = tool.plan(&json!({ "text": "你好" })).unwrap();
        assert_eq!(plan.format, SpeechFormat::Wav);
    }

    #[test]
    fn speech_ask_shows_the_full_text() {
        let tool = GenerateSpeech {
            runtime: speech_runtime(Some("alloy")),
        };
        let plan = tool
            .plan(&json!({ "text": "第一句。\n第二句。", "speed": 0.9 }))
            .unwrap();
        let ask = tool.ask_for(&plan).unwrap();
        assert_eq!(ask.kind, crate::tools::confirm::AskKind::Media);
        assert!(ask.summary.contains("alloy"));
        assert!(ask.preview.contains("第一句。\n第二句。"));
        assert!(ask.preview.contains("测试接入点"));
        assert!(ask.preview.contains("MP3"));
    }

    /// 云端 + 本地同时存在：当前音色跟提供方走，角色按「其他」固定提供方；
    /// 本地只输出 WAV；显式选择器可以混合使用两个提供方。
    #[test]
    fn speech_plan_mixes_cloud_and_local_providers() {
        let entries = vec![
            saved("cloud", "旁白", "Cherry"),
            saved("kivai_tts_matcha", "奶奶", "default"),
        ];
        let rt = speech_runtime_with(
            AsrProtocol::Auto,
            "https://api.test/v1",
            Some("kivai_tts_matcha"),
            CurrentVoice::Auto { voice: None },
            entries,
            true,
        );
        let tool = GenerateSpeech { runtime: rt };

        // 不传参数：当前提供方是本地插件，自动落到它的默认音色，格式降级为 WAV。
        let plan = tool.plan(&json!({ "text": "你好" })).unwrap();
        assert_eq!(plan.target.provider_id, "kivai_tts_matcha");
        assert_eq!(plan.target.voice, "default");
        assert_eq!(plan.format, SpeechFormat::Wav);
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("本地配音只输出 WAV")), "{:?}", plan.warnings);

        // role 固定到「其他」里的条目，即使当前提供方是本地插件也走云端。
        let plan = tool.plan(&json!({ "text": "你好", "role": "旁白" })).unwrap();
        assert_eq!(plan.target.provider_id, "cloud");
        assert_eq!(plan.target.voice, "Cherry");
        assert_eq!(plan.format, SpeechFormat::Mp3);
        let ask = tool.ask_for(&plan).unwrap();
        assert!(ask.preview.contains("指定角色"), "{}", ask.preview);
        assert!(ask.preview.contains("旁白"), "{}", ask.preview);
        assert!(ask.preview.contains("Cherry"), "{}", ask.preview);

        // 直接指定本地提供方 + 音色。
        let plan = tool
            .plan(&json!({ "text": "你好", "provider": "本地配音（Matcha）", "voice": "default" }))
            .unwrap();
        assert_eq!(plan.target.provider_id, "kivai_tts_matcha");

        // 本地音色不在清单里：失败并提示可用音色。
        let err = tool
            .plan(&json!({ "text": "你好", "provider": "kivai_tts_matcha", "voice": "nope" }))
            .unwrap_err();
        assert!(err.message().contains("default"), "{err}");

        // role 与冲突的 voice 一起传直接拒绝。
        let err = tool
            .plan(&json!({ "text": "你好", "role": "旁白", "voice": "default" }))
            .unwrap_err();
        assert!(err.message().contains("冲突") || err.message().contains("不一致"), "{err}");
    }

    /// 当前音色固定到本地角色时，只传 voice 也要按那个角色所属的提供方解析，
    /// 不能跟着提供方偏好跑到云端去；云端生成阶段拒绝音色时，报错要带角色/音色清单。
    #[test]
    fn speech_voice_follows_the_current_saved_roles_provider() {
        let entries = vec![
            saved("cloud", "龙安灵心", "longanlingxin"),
            saved("kivai_tts_matcha", "小红", "default"),
        ];
        let fixed = CurrentVoice::Saved {
            entry_id: "kivai_tts_matcha-小红-default".into(),
        };
        let tool = GenerateSpeech {
            runtime: speech_runtime_with(
                AsrProtocol::Auto,
                "https://api.test/v1",
                Some("cloud"),
                fixed,
                entries.clone(),
                true,
            ),
        };

        // 提供方偏好还是 cloud，但当前音色是本地角色小红：voice=小红 应落到本地插件。
        let plan = tool
            .plan(&json!({ "text": "你好", "voice": "小红" }))
            .unwrap();
        assert_eq!(plan.target.provider_id, "kivai_tts_matcha");
        assert_eq!(plan.target.voice, "default");
        assert_eq!(plan.format, SpeechFormat::Wav);

        // 本地当前提供方下填云端角色名：解析阶段就失败，并列出两个提供方的清单。
        let err = tool
            .plan(&json!({ "text": "你好", "voice": "龙安灵心" }))
            .unwrap_err();
        assert!(err.message().contains("longanlingxin"), "{err}");
        assert!(err.message().contains("默认"), "{err}");
        assert!(err.message().contains("本地配音（Matcha）"), "{err}");

        // 云端到合成阶段才拒绝音色（如把角色名当 voice 传过去）时，报错要附上清单。
        let failure = tool.explain_speech_failure(ToolFailure::failed(
            "生成配音失败：https://example.test/audio/speech 返回 HTTP 400。cosyvoice: Engine error [411]",
        ));
        assert!(failure.message().contains("可用的配音角色/音色"), "{}", failure.message());
        assert!(failure.message().contains("小红 → default"), "{}", failure.message());
        assert!(failure.message().contains("龙安灵心 → longanlingxin"), "{}", failure.message());
    }

    /// 当前提供方是云端时，别把另一个提供方的角色名原样透传给云端模型。
    #[test]
    fn cloud_voice_rejects_another_providers_role_name() {
        let entries = vec![
            saved("cloud", "龙安灵心", "longanlingxin"),
            saved("kivai_tts_matcha", "小红", "default"),
        ];
        let tool = GenerateSpeech {
            runtime: speech_runtime_with(
                AsrProtocol::Auto,
                "https://api.test/v1",
                Some("cloud"),
                CurrentVoice::Auto {
                    voice: Some("龙安灵心".into()),
                },
                entries,
                true,
            ),
        };
        let err = tool
            .plan(&json!({ "text": "你好", "voice": "小红" }))
            .unwrap_err();
        assert!(err.message().contains("本地配音（Matcha）"), "{err}");
        assert!(err.message().contains("longanlingxin"), "{err}");
    }

}
