//! 图像 / 视频生成。
//!
//! 这一层和 `web` 并列：都是**基础功能那层**的能力，深度AI 开关不影响它们。
//! 对话模型通过两个内置工具把活交给这里配好的媒体模型，结果再回到对话里。
//!
//! - `settings`  配置（选哪个接入点的哪个模型），以及解析成能发请求的凭据
//! - `commands`  给界面的两条设置命令
//! - `provider`  图像生成：Agnes 扩展接口 + 通用 OpenAI `/images/generations`
//! - `video`     视频生成：通用的异步任务接口（提交 / 轮询 / 下载）
//! - `video_api` 视频接口适配器：各家轮询地址/结果字段不一样的地方只放这里
//! - `runtime`   把配置、当前会话和用户这条消息的参考图绑在一起，给工具用
//! - `tools`     对话模型能调用的两个内置工具

pub mod commands;
pub mod provider;
pub mod runtime;
pub mod settings;
pub mod speech;
pub mod storage;
pub mod tools;
pub mod video;
pub mod video_api;

use crate::tools::ToolFailure;
use tokio_util::sync::CancellationToken;

/// 带着取消和总超时跑一段网络请求。
///
/// 媒体请求**必须**能被打断：一张 4K 图、一段 10 分钟的视频，用户按 Esc
/// 之后还挂在后台等是最糟的体验。取消优先于超时——先看到哪个就是哪个。
pub(crate) async fn guarded<T, F>(
    cancel: &CancellationToken,
    secs: u64,
    what: &str,
    fut: F,
) -> Result<T, ToolFailure>
where
    F: std::future::Future<Output = crate::error::Result<T>>,
{
    tokio::select! {
        _ = cancel.cancelled() => Err(ToolFailure::failed("已中断。")),
        r = tokio::time::timeout(std::time::Duration::from_secs(secs), fut) => match r {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(ToolFailure::failed(e.to_string())),
            Err(_) => Err(ToolFailure::failed(format!(
                "{what}超过 {secs} 秒没有回应，已放弃。"
            ))),
        }
    }
}
