//! 语音引擎注册表。
//!
//! 插件只带模型数据（`voice` 块），推理后端在宿主里。v1 只有 `sensevoice`；
//! 以后加别的模型家族，在这里加一个分支、在清单校验里加一个引擎名即可——
//! 前端和授权流程都不用懂模型格式。

use crate::deep::extension::manifest::VoiceSpec;
use std::path::Path;

/// 一段音频的识别结果。
///
/// `text` 是正文；`language` / `emotion` / `events` 是 SenseVoice 在句首给出的
/// 标签（语种、情感、背景事件如 BGM/笑声）。别的后端给不出标签时留空即可；
/// 界面语音输入只取 `text`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceResult {
    pub text: String,
    pub language: String,
    pub emotion: String,
    pub events: Vec<String>,
}

/// 一个可以跑推理的后端。阻塞、CPU/GPU 由后端自己决定；调用方在命令线程里
/// 同步调用，不跨 `.await` 持有。
pub trait VoiceEngine: Send {
    fn transcribe(&mut self, samples: &[f32], spec: &VoiceSpec) -> Result<VoiceResult, String>;
}

/// 按 `voice.engine` 载入后端。模型/词表路径已经由调用方按包根目录解析好。
pub fn load(
    spec: &VoiceSpec,
    model: &Path,
    tokens: &Path,
) -> Result<Box<dyn VoiceEngine>, String> {
    verify_sha256(model, spec.sha256.as_deref())?;
    match spec.engine.as_str() {
        "sensevoice" => {
            // `load` 对外返回 `String`（错误直接给界面看），宿主这边是 KivaiError；
            // 它的 Display 就是那句人话，转一道字符串即可。
            let env = crate::embedding::builtin::voice_environment()
                .map_err(|e| e.to_string())?;
            Ok(Box::new(super::sensevoice::SenseVoice::load(
                env, model, tokens,
            )?))
        }
        other => Err(format!(
            "不认识的语音引擎「{other}」；这个版本的 Kivai 只支持 sensevoice。"
        )),
    }
}

/// 清单里写了 `sha256` 才校验。241 MB 的模型算一遍几百毫秒，只在第一次
/// 载入时做一次；会话是缓存的，之后不再算。
fn verify_sha256(path: &Path, expected: Option<&str>) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path)
        .map_err(|e| format!("读取语音模型失败（{}）：{e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if actual != expected {
        return Err(format!(
            "语音模型校验不通过：清单写的是 {expected}，文件实际是 {actual}。\
             模型可能被改动或下载不完整，请重新获取。"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_check_rejects_a_tampered_file() {
        let path = std::env::temp_dir().join(format!(
            "kivai-voice-sha-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::write(&path, b"abc").expect("write");
        // SHA-256("abc") 的已知值。
        let ok = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_sha256(&path, Some(ok)).is_ok());
        assert!(verify_sha256(&path, Some(&"0".repeat(64))).is_err());
        let _ = std::fs::remove_file(path);
    }
}
