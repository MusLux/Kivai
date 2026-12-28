//! 音频理解：把一段 WAV 音频转成文字，附上客观数据和语音标签。
//!
//! 和 `kivai_ocr_image` 是同一个位置：读入的音频是「只读文件」，产出文本。
//! 转写后端取设置里选好的语音提供方（本机语音插件或云端语音模型，见
//! [`crate::voice::active_service`]），工具本身不知道当前是哪一种。
//!
//! 工具**只摆数据**：转写正文、峰值/RMS/削波/底噪/静音/语音活动/语速估算、
//! 语种/情感/背景事件标签。不给分数、不下「好/坏」结论——判断是模型的事。
//!
//! 只认未压缩 WAV（PCM 或浮点）。mp3、m4a、flac、视频抽音轨是用户的
//! 外部工具（ffmpeg / OpenMontage 等）的事，这里明确报错并说清楚怎么转。

use super::ui::INTERRUPTED;
use super::{Risk, Tool, ToolCtx, ToolFailure, arg_str_opt};
use crate::voice::file_audio;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;

/// 整段转写的等待上限。10 分钟音频分 20 段，本地 CPU 推理通常在一两分钟内。
const AUDIO_TIMEOUT: Duration = Duration::from_secs(900);

/// 转写一段 WAV 音频里的语音。
pub struct TranscribeAudio;

fn attachment_arg(args: &Value) -> Result<Option<String>, ToolFailure> {
    match args.get("attachment") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(ToolFailure::failed(
            "参数 attachment 要是一个字符串，填附件引用里的 id。",
        )),
    }
}

async fn read_file_bytes(path: std::path::PathBuf, name: &str) -> Result<Vec<u8>, ToolFailure> {
    let label = name.to_string();
    let joined = tokio::task::spawn_blocking(move || std::fs::read(&path)).await;
    match joined {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(ToolFailure::failed(format!(
            "读不了音频「{label}」：{error}"
        ))),
        Err(error) => Err(ToolFailure::failed(format!(
            "读取音频「{label}」的线程异常退出：{error}"
        ))),
    }
}

#[async_trait]
impl Tool for TranscribeAudio {
    fn name(&self) -> &'static str {
        "kivai_transcribe_audio"
    }

    fn group(&self) -> Option<&str> {
        Some("media")
    }

    fn group_label(&self) -> Option<&str> {
        Some("图片与媒体")
    }

    /// 和附件引用工具一样不归工作目录管：`path` 仍会按权限范围校验（没工作
    /// 目录时只有 `attachment` 能用），`attachment` 用的是会话里的音频附件。
    fn is_local(&self) -> bool {
        false
    }

    fn description(&self) -> &'static str {
        "转写一段 WAV 音频里的语音，返回转写正文、音频客观数据（峰值/RMS、\
         削波占比、底噪、静音占比、语音活动时长与段数、语速估算）和语音标签\
         （语种/情感/背景事件，只有本机语音插件给得出）。好坏自行判断。\
         只接受未压缩 WAV（PCM 或浮点），上限 200 MB、10 分钟；\
         mp3/m4a/flac 或视频音轨要先用外部工具转成 WAV。提供方跟随\
         「设置 → 模型 → 语音识别模型」。来源二选一：path（允许范围内的文件路径）\
         或 attachment（聊天里音频附件 id，上下文里写着 attachment=\"id\"）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "工作目录或允许范围内的 WAV 文件路径（和 attachment 二选一）。"
                },
                "attachment": {
                    "type": "string",
                    "description": "聊天里音频附件的引用 id，如 \"a1b2\"（和 path 二选一）。"
                }
            }
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn limits(&self) -> crate::tools::ToolLimits {
        crate::tools::ToolLimits {
            max_output_bytes: Some(crate::tools::limits::READ_BYTES),
            ..crate::tools::ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let path_arg = arg_str_opt(args, "path");
        let attachment = attachment_arg(args)?;
        let (name, bytes) = match (path_arg, attachment) {
            (None, None) => {
                return Err(ToolFailure::failed(
                    "要给 path（WAV 文件路径）或 attachment（聊天里音频附件的 id）之一。",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(ToolFailure::failed(
                    "path 和 attachment 只能给一个：磁盘上的文件用 path，聊天里的音频附件用 \
                     attachment。",
                ));
            }
            (Some(raw), None) => {
                let file = super::fs_common::resolve_for_read(ctx, &raw)?;
                if file.is_dir() {
                    return Err(ToolFailure::failed(format!(
                        "「{raw}」是一个目录，不是音频文件。要转写哪个文件请给出具体路径。"
                    )));
                }
                let meta = std::fs::metadata(&file).map_err(|error| {
                    ToolFailure::failed(format!(
                        "读不到音频「{}」的信息：{error}",
                        file.display()
                    ))
                })?;
                if meta.len() > file_audio::MAX_AUDIO_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "音频「{}」有 {}，超过上限 {}。先用外部工具截短或转成更小的 WAV 再试。",
                        file.display(),
                        crate::tools::human_size(meta.len()),
                        crate::tools::human_size(file_audio::MAX_AUDIO_BYTES)
                    )));
                }
                // 读整份文件前先看头：格式不对/太长/空文件直接说清楚，不必读 200 MB。
                file_audio::read_wav_info(&file, meta.len()).map_err(|error| {
                    ToolFailure::failed(format!(
                        "音频「{}」不能转写：{error}",
                        file.display()
                    ))
                })?;
                let name = file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.display().to_string());
                let bytes = read_file_bytes(file, &name).await?;
                (name, bytes)
            }
            (None, Some(id)) => {
                let Some(source) = ctx.attachments else {
                    return Err(ToolFailure::failed(
                        "现在读不了聊天音频附件（这一轮没有附件来源）。",
                    ));
                };
                let Some(audio) = source.read_audio(&id)? else {
                    return Err(ToolFailure::failed(format!(
                        "找不到音频附件「{id}」。可能已经删掉了，或者 id 抄错了；\
                         看一下上下文里的 attachment=\"…\" 再试。"
                    )));
                };
                let bytes = read_file_bytes(audio.path.clone(), &audio.name).await?;
                (audio.name, bytes)
            }
        };

        let Some(service) = ctx.audio_asr.clone() else {
            return Err(ToolFailure::failed(
                "语音识别当前不可用：到「设置 → 模型 → 语音识别模型」里配置本机语音插件\
                 或云端语音模型。",
            ));
        };

        let future = crate::voice::file_transcribe::transcribe_wav_bytes(
            service,
            &name,
            bytes,
            ctx.cancel.clone(),
        );
        let outcome = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(ToolFailure::failed(INTERRUPTED)),
            joined = tokio::time::timeout(AUDIO_TIMEOUT, future) => match joined {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) => {
                    return Err(ToolFailure::failed(format!("转写「{name}」失败：{error}")));
                }
                Err(_) => {
                    return Err(ToolFailure::failed(format!(
                        "转写「{name}」超过 {} 分钟还没完成。音频太长或语音模型太慢；\
                         先用外部工具切成几段再试，别连续重试。",
                        AUDIO_TIMEOUT.as_secs() / 60
                    )));
                }
            }
        };
        Ok(outcome.report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_matches_the_media_group() {
        assert_eq!(TranscribeAudio.name(), "kivai_transcribe_audio");
        assert_eq!(TranscribeAudio.group(), Some("media"));
        assert_eq!(TranscribeAudio.group_label(), Some("图片与媒体"));
        assert!(!TranscribeAudio.is_local());
        assert_eq!(
            TranscribeAudio.required_mode(),
            crate::permission::PermissionMode::ReadOnly
        );
        assert_eq!(TranscribeAudio.risk(), Risk::Read);
        assert!(!TranscribeAudio.needs_confirmation());
    }

    #[test]
    fn schema_offers_path_or_attachment() {
        let params = TranscribeAudio.parameters();
        let props = params["properties"].as_object().expect("properties");
        assert!(props.contains_key("path"));
        assert!(props.contains_key("attachment"));
        assert!(params.get("required").is_none());
    }
}
