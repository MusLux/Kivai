//! 「眼睛」的三个工具：截一个窗口、读一个图片文件、识别图片里的文字。
//!
//! 前两个是**只读**（`Risk::Read`，不弹确认），产出不是一段文本，而是一张真正
//! 随下一轮请求发出去的图。图片通过 [`ToolCtx::images`](crate::tools::ToolCtx)
//! 交给 agent 循环，循环会为它补一条 user 消息（两家协议都只在这个角色上稳定
//! 支持图片；`tool` 角色只收文本）。
//!
//! `kivai_ocr_image` 不一样：它产出的是**文本**，识别在本机完成（引擎来自
//! [`ToolCtx::ocr`](crate::tools::ToolCtx)），图片不出网。没有可用引擎时它
//! 照实说去哪个设置项开启，不退回「让模型自己看」。
//!
//! ## 为什么截图要模型先列窗口
//!
//! 标题是**逐字匹配**的（和 `kivai_ui_*` 同一套 `WindowQuery`）：不猜、不做包含
//! 匹配。模型编一个「记事本」但真实标题是「无标题 - 记事本」时，用户看到的应该是
//! 一条带候选的失败，而不是一张它以为截到了的别的窗口。所以说明里明确要求先
//! `kivai_ui_windows`，照着抄标题。

use super::ui::{self, INTERRUPTED};
use super::{Risk, Tool, ToolCtx, ToolFailure, arg_str};
use crate::capture;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;

/// 截一个已经打开的窗口。
pub struct Screenshot;

#[async_trait]
impl Tool for Screenshot {
    fn name(&self) -> &'static str {
        "kivai_screenshot"
    }

    fn group(&self) -> Option<&str> {
        Some("ui")
    }

    fn group_label(&self) -> Option<&str> {
        Some("窗口与控件")
    }

    fn description(&self) -> &'static str {
        "截取一个**已经打开**的窗口的画面，图片会进你下一轮的上下文，你能直接看到。\
         先用 kivai_ui_windows 列窗口，把标题**逐字**抄进 window（大小写不敏感）；同名窗口用 pid 区分。\
         找不到或多个匹配都失败并列候选，不要猜标题。窗口必须**没最小化**；少数 GPU 独占渲染的窗口\
         （部分浏览器/播放器/游戏）系统接口取不到画面，这时只有它最前台才从屏幕取——Kivai 不会自己抢焦点。\
         截不到就如实说，别凭想象描述。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window": {
                    "type": "string",
                    "description": "窗口标题，逐字一致（大小写不敏感）；先用 kivai_ui_windows 查。"
                },
                "pid": {
                    "type": "integer",
                    "description": "可选；标题相同但属于不同进程时指定。"
                }
            },
            "required": ["window"]
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let query = ui::parse_window_query(args)?;
        let image = capture::capture_window(query, ctx.cancel.clone()).await?;
        let caption = image.caption.clone();
        // 先交图再回文本：超上限时这里返回失败，模型看到的是「图片太多」，
        // 而不是「截到了但你没看见」。
        ctx.images.offer(image)?;
        Ok(format!(
            "截取了{caption}。图片已经附在后面的消息里，直接看就行。"
        ))
    }
}

/// 读工作目录里的一张图片文件。
pub struct ReadImage;

#[async_trait]
impl Tool for ReadImage {
    fn name(&self) -> &'static str {
        "kivai_read_image"
    }

    fn group(&self) -> Option<&str> {
        Some("media")
    }

    fn group_label(&self) -> Option<&str> {
        Some("图片与媒体")
    }

    fn description(&self) -> &'static str {
        "读一张图片文件（PNG / JPEG / GIF / WebP / BMP），图片会进你下一轮的上下文。\
         只能读允许范围内的文件（路径规则同 kivai_read_file）。\
         一次一张，上限 20 MB、4000 万像素；太大的图先缩小，原图不动。\
         读文本文件用 kivai_read_file。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "图片路径（相对工作目录或绝对路径），必须在允许范围内。"
                }
            },
            "required": ["path"]
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let raw = arg_str(args, "path")?;
        let file = super::fs_common::resolve_for_read(ctx, &raw)?;
        if file.is_dir() {
            return Err(ToolFailure::failed(format!(
                "「{raw}」是一个目录，不是图片文件。要看它里面有什么请用 kivai_list_dir。"
            )));
        }

        // 解码是同步的 CPU/IO 活，塞进 blocking 线程；超时和取消走和 UI 工具
        // 同一套语义——读图不该让整轮无限期挂着。
        let cancel = ctx.cancel.clone();
        let handle = tokio::task::spawn_blocking(move || capture::load_image_file(&file));
        let image = tokio::select! {
            _ = cancel.cancelled() => return Err(ToolFailure::failed(INTERRUPTED)),
            joined = tokio::time::timeout(capture::TIMEOUT, handle) => match joined {
                Ok(Ok(Ok(image))) => image,
                Ok(Ok(Err(failure))) => return Err(failure),
                Ok(Err(join_err)) => {
                    return Err(ToolFailure::failed(format!(
                        "读图片的线程异常结束（{join_err}），这次没有读到。"
                    )));
                }
                Err(_) => {
                    return Err(ToolFailure::failed(format!(
                        "读图片超过 {} 毫秒还没回来。文件可能太大或者在一个很慢的磁盘上；\
                         先别连续重试。",
                        capture::TIMEOUT.as_millis()
                    )));
                }
            }
        };

        let caption = image.caption.clone();
        ctx.images.offer(image)?;
        Ok(format!(
            "读取了{caption}。图片已经附在后面的消息里，直接看就行。"
        ))
    }
}

/// 识别一张图片里的文字（文字识别）。
///
/// 和 `kivai_read_image` 是两条路：那条把图发给模型自己看，这条只把识别出的
/// 文本交给模型——扫描件、截图里的大段文字用这条更省上下文，也不要求模型
/// 本身支持视觉输入。识别引擎取设置里选好的提供方：本机 PP-OCR 包或云端
/// 视觉模型；本机包不落盘、不出网，云端模型会把图片发到接入点。
pub struct OcrImage;

/// 单张图识别的等待上限。含首次载入模型；正常一张截图是秒级。
const OCR_TIMEOUT: Duration = Duration::from_secs(60);
/// 交给模型的上限。一页密集文字的识别结果通常一万多字，5 万足够放下几页。
const OCR_MAX_CHARS: usize = 50_000;

#[async_trait]
impl Tool for OcrImage {
    fn name(&self) -> &'static str {
        "kivai_ocr_image"
    }

    fn group(&self) -> Option<&str> {
        Some("media")
    }

    fn group_label(&self) -> Option<&str> {
        Some("图片与媒体")
    }

    fn description(&self) -> &'static str {
        "识别一张图片里的文字（中文和英文），用设置里选好的识别提供方\
         （本机识别包或云端视觉模型）。适合截图、照片、扫描件和没有文字层的图；\
         PDF 文字层用 kivai_read_file。只能读允许范围内的文件，一次一张，\
         上限 20 MB、4000 万像素；返回纯文本，最多 5 万字。要模型自己看图\
         （版面、图表、界面元素）用 kivai_read_image。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "图片路径（相对工作目录或绝对路径），必须在允许范围内。"
                }
            },
            "required": ["path"]
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let raw = arg_str(args, "path")?;
        let file = super::fs_common::resolve_for_read(ctx, &raw)?;
        if file.is_dir() {
            return Err(ToolFailure::failed(format!(
                "「{raw}」是一个目录，不是图片文件。要看它里面有什么请用 kivai_list_dir。"
            )));
        }
        let Some(ocr) = ctx.ocr.clone() else {
            return Err(ToolFailure::failed(
                "文字识别当前不可用：到「设置 → 模型 → 文字识别/视觉模型」里配置本机识别包\
                 或云端视觉模型。",
            ));
        };

        let meta = std::fs::metadata(&file).map_err(|e| {
            ToolFailure::failed(format!("读不到图片「{}」的信息：{e}", file.display()))
        })?;
        if meta.len() > capture::MAX_FILE_BYTES {
            return Err(ToolFailure::failed(format!(
                "图片「{}」有 {}，超过上限 {}。先缩小它，或者换一张。",
                file.display(),
                crate::tools::human_size(meta.len()),
                crate::tools::human_size(capture::MAX_FILE_BYTES)
            )));
        }

        // 读盘、解码和识别都是同步的 CPU/IO 活，塞进 blocking 线程；取消和
        // 超时语义和读图一致——识别不该让整轮无限期挂着。
        let cancel = ctx.cancel.clone();
        let path = file.clone();
        let handle = tokio::task::spawn_blocking(move || -> Result<String, ToolFailure> {
            let bytes = std::fs::read(&path)
                .map_err(|e| ToolFailure::failed(format!("读不了「{}」：{e}", path.display())))?;
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let image = capture::decode_image_for_ocr(&name, &bytes)?;
            ocr.recognize(&image).map_err(|e| {
                ToolFailure::failed(format!("识别「{}」失败：{e}", path.display()))
            })
        });
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(ToolFailure::failed(INTERRUPTED)),
            joined = tokio::time::timeout(OCR_TIMEOUT, handle) => match joined {
                Ok(Ok(Ok(text))) => text,
                Ok(Ok(Err(failure))) => return Err(failure),
                Ok(Err(join_err)) => {
                    return Err(ToolFailure::failed(format!(
                        "识别的线程异常结束（{join_err}），这次没有识别出文字。"
                    )));
                }
                Err(_) => {
                    return Err(ToolFailure::failed(format!(
                        "识别超过 {} 秒还没回来。图片可能太大；先缩小它再试，\
                         别连续重试。",
                        OCR_TIMEOUT.as_secs()
                    )));
                }
            }
        };

        let text = text.trim();
        if text.is_empty() {
            return Ok(format!(
                "「{raw}」里没有识别到文字。它可能是纯图形、照片，或者文字太模糊。"
            ));
        }
        let total = text.chars().count();
        if total > OCR_MAX_CHARS {
            let head: String = text.chars().take(OCR_MAX_CHARS).collect();
            return Ok(format!(
                "{head}\n\n（识别结果共 {total} 字，这里只给了前 {OCR_MAX_CHARS} 字。\
                 要后面的内容请把图片切小一点再识别。）"
            ));
        }
        Ok(text.to_string())
    }
}
