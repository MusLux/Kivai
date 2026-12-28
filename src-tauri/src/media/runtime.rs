//! 一轮对话里可用的媒体能力。
//!
//! `MediaRuntime` 在 `turn::prepare` **之前**构造：只有 Key 解得开、配置完整，
//! 工具才会出现，提示词里才会说「你可以生成图片/视频」。它不持有事件通道，
//! 也不持有取消令牌——进度通过每次调用传进来的闭包发（事件才能带上准确的
//! `call.id`），取消用工具自己那份 `ToolCtx.cancel`。
//!
//! 参考图只存**用户这一条消息的附件**：历史里的图、上一轮生成的图都不算。
//! 用户想改上一轮那张，得重新附图——这条要同时写进工具描述。

use crate::capture::CapturedImage;
use crate::media::provider::{self, GeneratedImage, ImageRequest};
use crate::media::settings::ResolvedMedia;
use crate::media::speech::{self, SpeechFormat};
use crate::speech::engine::SynthRequest;
use crate::speech::provider::ResolvedVoice;
use crate::speech::registry::SpeechHub;
use std::sync::Arc;
use crate::media::storage::{self, FallbackNote, MediaPolicy, PreparedOutput};
use crate::media::video::{self, VideoRequest};
use crate::tools::ToolFailure;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub struct MediaRuntime {
    http: reqwest::Client,
    session_id: String,
    /// 用户配置的媒体根（设置页那一项）。
    configured_root: PathBuf,
    /// 内置默认目录；配置的根不可用时落在这里。
    fallback_root: PathBuf,
    /// 用户指定 `output_dir` 时按哪一档权限判、边界在哪。
    policy: MediaPolicy,
    image: Option<ResolvedMedia>,
    video: Option<ResolvedMedia>,
    speech: Option<Arc<SpeechHub>>,
    reference: Vec<CapturedImage>,
}

/// 已经落盘的视频。
pub struct SavedVideo {
    pub path: PathBuf,
    pub bytes: u64,
    pub external: bool,
    /// 用户指定的目录用不了时的原因（文件已经落在默认目录）。
    pub note: Option<FallbackNote>,
}

/// 已经落盘的配音。
pub struct SavedSpeech {
    pub path: PathBuf,
    pub bytes: u64,
    pub format: SpeechFormat,
    /// 本地引擎的实际采样率；云端未知时为 0。
    pub sample_rate: u32,
    pub external: bool,
    pub note: Option<FallbackNote>,
    /// 本地引擎的提示（比如词典里找不到的字词被跳过）。
    pub warnings: Vec<String>,
}

impl MediaRuntime {
    pub fn new(
        http: reqwest::Client,
        session_id: impl Into<String>,
        configured_root: PathBuf,
        fallback_root: PathBuf,
        policy: MediaPolicy,
        image: Option<ResolvedMedia>,
        video: Option<ResolvedMedia>,
        speech: Option<Arc<SpeechHub>>,
        reference: Vec<CapturedImage>,
    ) -> Self {
        Self {
            http,
            session_id: session_id.into(),
            configured_root,
            fallback_root,
            policy,
            image,
            video,
            speech,
            reference,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn configured_root(&self) -> &Path {
        &self.configured_root
    }

    pub fn fallback_root(&self) -> &Path {
        &self.fallback_root
    }

    pub fn policy(&self) -> &MediaPolicy {
        &self.policy
    }

    pub fn has_image(&self) -> bool {
        self.image.is_some()
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    pub fn has_speech(&self) -> bool {
        self.speech.is_some()
    }

    pub fn has_any(&self) -> bool {
        self.has_image() || self.has_video() || self.has_speech()
    }

    /// 工具层解析音色要用：云端 + 本地提供方和这一轮固定的配音配置。
    pub fn speech_hub(&self) -> Option<&SpeechHub> {
        self.speech.as_deref()
    }

    /// 确认框里要写的「发往哪个接入点的哪个模型」。
    pub fn image_target(&self) -> Option<(&str, &str)> {
        self.image
            .as_ref()
            .map(|m| (m.endpoint_label.as_str(), m.model.as_str()))
    }

    pub fn video_target(&self) -> Option<(&str, &str)> {
        self.video
            .as_ref()
            .map(|m| (m.endpoint_label.as_str(), m.model.as_str()))
    }

    pub fn has_reference(&self) -> bool {
        !self.reference.is_empty()
    }

    pub fn reference_count(&self) -> usize {
        self.reference.len()
    }

    pub async fn generate_image(
        &self,
        prompt: String,
        size: String,
        ratio: Option<String>,
        use_reference: bool,
        cancel: &CancellationToken,
    ) -> Result<GeneratedImage, ToolFailure> {
        let media = self
            .image
            .as_ref()
            .ok_or_else(|| ToolFailure::failed("没有配置图像模型，现在不能生成图片。"))?;
        let reference = if use_reference {
            self.reference.clone()
        } else {
            Vec::new()
        };
        let req = ImageRequest {
            prompt,
            size,
            ratio,
            reference,
        };
        provider::generate_image(&self.http, media, &req, cancel).await
    }

    pub async fn generate_video(
        &self,
        req: VideoRequest,
        output: &PreparedOutput,
        cancel: &CancellationToken,
        progress: &(dyn Fn(Option<u32>, &str) + Send + Sync),
    ) -> Result<SavedVideo, ToolFailure> {
        let media = self
            .video
            .as_ref()
            .ok_or_else(|| ToolFailure::failed("没有配置视频模型，现在不能生成视频。"))?;
        let remote = video::run(&self.http, media, &req, cancel, progress).await?;

        let name = format!("{}.{}", storage::new_file_stem(), video::extension(&remote));

        // 先试用户指定的目录。写不进去就回落默认目录——接口本身已经成功、
        // 钱已经花了，不能因为落地那一刻的目录问题把结果丢掉。
        // 准备阶段就失败的（建不了、写不进）也要把原因带给用户。
        let mut note = output.fallback_note();
        if let Some(dir) = output.dir() {
            if let Err(reason) = ensure_dir(dir) {
                note = Some(FallbackNote {
                    requested: dir.display().to_string(),
                    reason,
                });
            } else {
                match video::download_to(&self.http, &remote, &dir.join(&name), cancel).await {
                    Ok(bytes) => {
                        return Ok(SavedVideo {
                            path: dir.join(&name),
                            bytes,
                            external: true,
                            note: None,
                        });
                    }
                    Err(e) => {
                        note = Some(FallbackNote {
                            requested: dir.display().to_string(),
                            reason: e.message().to_string(),
                        });
                    }
                }
            }
        }

        let (root, root_note) = storage::prepare_media_root(
            &self.configured_root,
            &self.fallback_root,
        )?;
        let dir = storage::videos_dir(&root, &self.session_id);
        let path = dir.join(name);
        let bytes = video::download_to(&self.http, &remote, &path, cancel).await?;
        Ok(SavedVideo {
            path,
            bytes,
            external: false,
            note: note.or(root_note),
        })
    }

    pub async fn generate_speech(
        &self,
        target: &ResolvedVoice,
        req: SynthRequest,
        output: &PreparedOutput,
        cancel: &CancellationToken,
    ) -> Result<SavedSpeech, ToolFailure> {
        let hub = self
            .speech
            .as_ref()
            .ok_or_else(|| ToolFailure::failed("配音当前不可用。"))?;
        let audio = hub.synthesize(target, req, cancel).await?;
        let warnings = audio.warnings.clone();
        let sample_rate = audio.sample_rate;

        let name = format!("{}.{}", storage::new_file_stem(), audio.format.extension());

        let mut note = output.fallback_note();
        if let Some(dir) = output.dir() {
            if let Err(reason) = ensure_dir(dir) {
                note = Some(FallbackNote {
                    requested: dir.display().to_string(),
                    reason,
                });
            } else {
                let path = dir.join(&name);
                match speech::save_atomic(&path, &audio.bytes, cancel).await {
                    Ok(bytes) => {
                        return Ok(SavedSpeech {
                            path,
                            bytes,
                            format: audio.format,
                            sample_rate,
                            external: true,
                            note: None,
                            warnings: warnings.clone(),
                        });
                    }
                    Err(e) => {
                        note = Some(FallbackNote {
                            requested: dir.display().to_string(),
                            reason: e.message().to_string(),
                        });
                    }
                }
            }
        }

        let (root, root_note) = storage::prepare_media_root(
            &self.configured_root,
            &self.fallback_root,
        )?;
        let dir = storage::audio_dir(&root, &self.session_id);
        let path = dir.join(name);
        let bytes = speech::save_atomic(&path, &audio.bytes, cancel).await?;
        Ok(SavedSpeech {
            path,
            bytes,
            format: audio.format,
            sample_rate,
            external: false,
            note: note.or(root_note),
            warnings,
        })
    }
}

/// 用户指定的目录还在不在。生成可能要等几分钟，这期间目录可能被删/改名。
fn ensure_dir(dir: &Path) -> std::result::Result<(), String> {
    if dir.is_dir() {
        Ok(())
    } else {
        Err("这个文件夹在生成过程中不见了".into())
    }
}

/// 会话 id 当目录名用。正常会话 id 本来就是安全的，这里只是不让任何意外字符
/// 变成路径分隔符（`..`、`\`、`/`）。
pub fn safe_component(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() { "unknown".to_string() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_component_strips_path_separators() {
        assert_eq!(safe_component("../a/b"), "___a_b");
        assert_eq!(safe_component("abc-123_x"), "abc-123_x");
        assert_eq!(safe_component(""), "unknown");
    }
}
