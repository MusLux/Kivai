//! 插件包里的用户克隆音色（`voices/` 目录）。
//!
//! 2026-12-16 定：克隆音色就是插件的一个音色参数，和清单里的内置音色同级；
//! 文件跟着插件包走，放在包内 `voices/`：
//!
//! ```text
//! <插件包>/
//!   extension.json          不动（授权指纹 manifest_hash 绑的是它）
//!   voices/
//!     voices.json           宿主管理的克隆音色清单
//!     clone-1.wav           参考音频（48 kHz 立体声 16-bit PCM）
//! ```
//!
//! 只允许清单声明了 `tts.voiceClone: true` 且引擎支持参考音频的插件有克隆音色；
//! 内置音色只读，增删改只作用在 `voices.json` 里的条目上。界面入口由宿主提供，
//! 显不显示看 `TtsSpec::voice_clone()`。

use crate::deep::extension::manifest::{TtsSpec, TtsVoice};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;

pub const USER_VOICES_DIR: &str = "voices";
pub const USER_VOICES_FILE: &str = "voices.json";
pub const MAX_CLONED_VOICES: usize = 32;
const MAX_LABEL_CHARS: usize = 64;
const VERSION: u32 = 1;
/// 单个参考音频上限，和清单 `referenceAudio` 的 64 MiB 对齐。
pub const MAX_REFERENCE_AUDIO_BYTES: u64 = 64 * 1024 * 1024;

/// `voices.json` 里的一条克隆音色。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredVoice {
    pub id: String,
    pub label: String,
    /// `voices/` 里的文件名（只有文件名，不带目录）。
    pub file: String,
    /// 参考音频的 SHA-256（小写十六进制）。
    #[serde(default)]
    pub sha256: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct VoicesFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    voices: Vec<StoredVoice>,
}

impl Default for VoicesFile {
    fn default() -> Self {
        Self {
            version: VERSION,
            voices: Vec::new(),
        }
    }
}

/// 这个提供方是否开放克隆音色（清单声明 + 引擎支持，校验已保证成对）。
pub fn clone_supported(spec: &TtsSpec) -> bool {
    spec.voice_clone() && spec.supports_reference_audio()
}

fn strict_read(root: &Path) -> Result<VoicesFile, String> {
    let path = root.join(USER_VOICES_DIR).join(USER_VOICES_FILE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(VoicesFile::default()),
        Err(e) => return Err(format!("读取「{}」失败：{e}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(VoicesFile::default());
    }
    let file: VoicesFile = serde_json::from_str(&raw)
        .map_err(|e| format!("「{}」不是合法的音色清单：{e}", path.display()))?;
    if file.version > VERSION {
        return Err(format!(
            "「{}」的版本 {} 比当前支持的 {VERSION} 新，请升级 Kivai。",
            path.display(),
            file.version
        ));
    }
    Ok(file)
}

fn write_file(root: &Path, file: &VoicesFile) -> Result<(), String> {
    let dir = root.join(USER_VOICES_DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建「{}」失败：{e}", dir.display()))?;
    let path = dir.join(USER_VOICES_FILE);
    let tmp = dir.join(format!("{USER_VOICES_FILE}.tmp"));
    let json = serde_json::to_vec_pretty(file)
        .map_err(|e| format!("序列化克隆音色清单失败：{e}"))?;
    std::fs::write(&tmp, &json)
        .map_err(|e| format!("写入「{}」失败：{e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        // Windows 上目标存在时 rename 可能失败：删掉再换一次。
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path).map_err(|_| {
            let _ = std::fs::remove_file(&tmp);
            format!("更新「{}」失败：{e}", path.display())
        })?;
    }
    Ok(())
}

fn valid_label_raw(label: &str) -> bool {
    let label = label.trim();
    !label.is_empty()
        && label.chars().count() <= MAX_LABEL_CHARS
        && !label.chars().any(char::is_control)
}

fn label_key(label: &str) -> String {
    label.trim().to_lowercase()
}

/// 包内一个安全的文件名校验：只有一段普通路径、`.wav` 结尾、不是符号链接、是文件。
fn checked_audio_path(root: &Path, file: &str) -> Option<std::path::PathBuf> {
    if file.trim() != file || file.is_empty() || file.chars().any(char::is_control) {
        return None;
    }
    let path = Path::new(file);
    if path.components().count() != 1 {
        return None;
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
        != Some("wav")
    {
        return None;
    }
    let full = root.join(USER_VOICES_DIR).join(path);
    let meta = std::fs::symlink_metadata(&full).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(full)
}

/// 读出可用的克隆音色（坏条目跳过，不拖垮整个提供方）。
fn valid_cloned(root: &Path, builtin: &[TtsVoice]) -> Vec<StoredVoice> {
    let file = match strict_read(root) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("[配音] {e}");
            return Vec::new();
        }
    };
    let builtin_ids: HashSet<String> = builtin.iter().map(|v| v.id.to_lowercase()).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for voice in file.voices {
        let id = voice.id.trim();
        let label = voice.label.trim();
        if id.is_empty()
            || id.chars().count() > 64
            || id.chars().any(char::is_control)
            || label.is_empty()
            || label.chars().count() > MAX_LABEL_CHARS
            || label.chars().any(char::is_control)
            || builtin_ids.contains(&id.to_lowercase())
            || !seen.insert(id.to_lowercase())
        {
            continue;
        }
        let Some(full) = checked_audio_path(root, &voice.file) else {
            continue;
        };
        match std::fs::metadata(&full) {
            Ok(meta) if meta.len() > 0 && meta.len() <= MAX_REFERENCE_AUDIO_BYTES => {}
            _ => continue,
        }
        out.push(StoredVoice {
            id: id.to_string(),
            label: label.to_string(),
            file: voice.file,
            sha256: voice.sha256,
        });
    }
    out
}

/// 提供方的完整音色集合：清单内置音色在前（`cloned = false`），克隆音色在后。
/// 清单没声明 `tts.voiceClone: true` 的插件不读 `voices/`（只给内置音色）。
pub fn merged(spec: &TtsSpec, root: &Path) -> Vec<(TtsVoice, bool)> {
    merged_with_builtin(
        spec.voices(),
        spec.voice_clone() && spec.supports_reference_audio(),
        root,
    )
}

/// 同上，但直接收内置音色切片（MOSS 引擎手里只有 `MossTts`，不必再造一份 `TtsSpec`）。
pub fn merged_with_builtin(
    builtin: &[TtsVoice],
    allow_cloned: bool,
    root: &Path,
) -> Vec<(TtsVoice, bool)> {
    let mut out: Vec<(TtsVoice, bool)> = builtin.iter().map(|v| (v.clone(), false)).collect();
    if !allow_cloned {
        return out;
    }
    for voice in valid_cloned(root, builtin) {
        out.push((
            TtsVoice {
                id: voice.id,
                label: voice.label,
                default: false,
                reference_audio: Some(format!("{USER_VOICES_DIR}/{}", voice.file)),
            },
            true,
        ));
    }
    out
}

fn ensure_unique_label(
    spec: &TtsSpec,
    stored: &[StoredVoice],
    label: &str,
    skip_id: Option<&str>,
) -> Result<(), String> {
    let key = label_key(label);
    let taken = spec
        .voices()
        .iter()
        .any(|v| label_key(&v.label) == key)
        || stored.iter().any(|v| {
            skip_id
                .map(|id| !v.id.eq_ignore_ascii_case(id))
                .unwrap_or(true)
                && label_key(&v.label) == key
        });
    if taken {
        return Err(format!("已经有叫「{}」的音色了，换个名字。", label.trim()));
    }
    Ok(())
}

fn validate_reference_audio(spec: &TtsSpec, bytes: &[u8]) -> Result<(), String> {
    match spec {
        TtsSpec::MossNano(_) => super::moss::validate_reference_wav_bytes(bytes),
        TtsSpec::Matcha(_) => Err("matcha 引擎不支持参考音频音色。".into()),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// 界面「新增克隆音色」：校验参考音频并复制进插件包的 `voices/`。
pub fn add(
    root: &Path,
    spec: &TtsSpec,
    label: &str,
    source: &Path,
) -> Result<StoredVoice, String> {
    if !clone_supported(spec) {
        return Err("这个配音插件没有声明支持克隆音色（tts.voiceClone）。".into());
    }
    let label = label.trim();
    if !valid_label_raw(label) {
        return Err(format!(
            "音色名不能为空，最长 {MAX_LABEL_CHARS} 个字符，不能包含控制字符。"
        ));
    }
    let meta = std::fs::metadata(source)
        .map_err(|e| format!("读不到参考音频「{}」：{e}", source.display()))?;
    if !meta.is_file() {
        return Err(format!("「{}」不是文件。", source.display()));
    }
    if meta.len() == 0 {
        return Err("参考音频是空文件。".into());
    }
    if meta.len() > MAX_REFERENCE_AUDIO_BYTES {
        return Err(format!(
            "参考音频有 {}，超过 64 MiB 上限。",
            crate::tools::human_size(meta.len())
        ));
    }
    let bytes = std::fs::read(source)
        .map_err(|e| format!("读不了参考音频「{}」：{e}", source.display()))?;
    validate_reference_audio(spec, &bytes)
        .map_err(|e| format!("参考音频不可用：{e}"))?;

    let mut file = strict_read(root)?;
    if file.voices.len() >= MAX_CLONED_VOICES {
        return Err(format!("克隆音色最多 {MAX_CLONED_VOICES} 个，先删掉不用的再添加。"));
    }
    ensure_unique_label(spec, &file.voices, label, None)?;

    let taken: HashSet<String> = spec
        .voices()
        .iter()
        .map(|v| v.id.to_lowercase())
        .chain(file.voices.iter().map(|v| v.id.to_lowercase()))
        .collect();
    let mut n = 1usize;
    let id = loop {
        let candidate = format!("clone-{n}");
        if !taken.contains(&candidate) {
            break candidate;
        }
        n += 1;
    };
    let wav_name = format!("{id}.wav");
    let dir = root.join(USER_VOICES_DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建「{}」失败：{e}", dir.display()))?;
    let dest = dir.join(&wav_name);
    std::fs::write(&dest, &bytes)
        .map_err(|e| format!("写入「{}」失败：{e}", dest.display()))?;

    let entry = StoredVoice {
        id,
        label: label.to_string(),
        file: wav_name,
        sha256: sha256_hex(&bytes),
    };
    file.version = VERSION;
    file.voices.push(entry.clone());
    if let Err(e) = write_file(root, &file) {
        let _ = std::fs::remove_file(&dest);
        return Err(e);
    }
    Ok(entry)
}

/// 改一条克隆音色的显示名；内置音色不能改。
pub fn rename(
    root: &Path,
    spec: &TtsSpec,
    voice_id: &str,
    label: &str,
) -> Result<StoredVoice, String> {
    let label = label.trim();
    if !valid_label_raw(label) {
        return Err(format!(
            "音色名不能为空，最长 {MAX_LABEL_CHARS} 个字符，不能包含控制字符。"
        ));
    }
    let mut file = strict_read(root)?;
    let Some(idx) = file
        .voices
        .iter()
        .position(|v| v.id.eq_ignore_ascii_case(voice_id.trim()))
    else {
        return Err("这个音色不是克隆音色（或已经不存在），不能改名。".into());
    };
    let current_id = file.voices[idx].id.clone();
    ensure_unique_label(spec, &file.voices, label, Some(&current_id))?;
    file.voices[idx].label = label.to_string();
    let updated = file.voices[idx].clone();
    write_file(root, &file)?;
    Ok(updated)
}

/// 删一条克隆音色（连同参考音频文件）；内置音色不能删。
pub fn remove(root: &Path, _spec: &TtsSpec, voice_id: &str) -> Result<(), String> {
    let mut file = strict_read(root)?;
    let Some(idx) = file
        .voices
        .iter()
        .position(|v| v.id.eq_ignore_ascii_case(voice_id.trim()))
    else {
        return Err("这个音色不是克隆音色（或已经不存在），不能删除。".into());
    };
    let removed = file.voices.remove(idx);
    write_file(root, &file)?;
    if let Some(path) = checked_audio_path(root, &removed.file) {
        if let Err(e) = std::fs::remove_file(&path) {
            return Err(format!(
                "音色「{}」已从列表移除，但参考音频文件删不掉：\n{}\n（{e}）\n请手动删除这个文件；不删也不影响其它音色使用。",
                removed.label,
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::extension::manifest::MossTts;
    use std::path::PathBuf;

    struct TempDir {
        path: PathBuf,
    }
    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "kivai-voice-store-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn moss_spec(voice_clone: bool) -> TtsSpec {
        TtsSpec::MossNano(Box::new(MossTts {
            voices: vec![
                TtsVoice {
                    id: "Junhao".into(),
                    label: "内置".into(),
                    default: true,
                    reference_audio: None,
                },
                TtsVoice {
                    id: "custom".into(),
                    label: "包内参考".into(),
                    default: false,
                    reference_audio: Some("voices/custom.wav".into()),
                },
            ],
            voice_clone,
            variant: "default".into(),
            tts_meta: String::new(),
            codec_meta: String::new(),
            prompt_manifest: String::new(),
            tokenizer: String::new(),
            prefill: String::new(),
            decode_step: String::new(),
            local_fixed_sampled_frame: String::new(),
            global_data: String::new(),
            local_data: String::new(),
            codec_encode: String::new(),
            codec_encode_data: String::new(),
            codec_decode: String::new(),
            codec_decode_data: String::new(),
            sample_rate: 48000,
            sha256: Default::default(),
        }))
    }

    fn write_reference_wav(path: &Path) {
        let pcm = crate::speech::audio::wav_channels(&[0.0, 0.0, 0.25, -0.25], 2, 48000);
        std::fs::write(path, pcm).unwrap();
    }

    fn write_bad_wav(path: &Path) {
        let pcm = crate::speech::audio::wav_channels(&[0.0, 0.25], 1, 16000);
        std::fs::write(path, pcm).unwrap();
    }

    #[test]
    fn add_rename_remove_cloned_voice_in_package() {
        let dir = TempDir::new("crud");
        let spec = moss_spec(true);
        let src = dir.path.join("src.wav");
        write_reference_wav(&src);

        let entry = add(&dir.path, &spec, " 我的声音 ", &src).unwrap();
        assert_eq!(entry.id, "clone-1");
        assert_eq!(entry.label, "我的声音");
        assert!(dir.path.join("voices/clone-1.wav").is_file());
        assert!(dir.path.join("voices/voices.json").is_file());

        let merged_voices = merged(&spec, &dir.path);
        assert_eq!(merged_voices.len(), 3);
        assert!(merged_voices[0].1 == false);
        assert!(merged_voices[2].1);
        assert_eq!(merged_voices[2].0.id, "clone-1");
        assert_eq!(
            merged_voices[2].0.reference_audio.as_deref(),
            Some("voices/clone-1.wav")
        );

        // 重名、撞内置名都拒。
        assert!(add(&dir.path, &spec, "我的声音", &src).is_err());
        assert!(add(&dir.path, &spec, "内置", &src).is_err());

        // 只读内置音色不能改名/删除。
        assert!(rename(&dir.path, &spec, "Junhao", "改了").is_err());
        assert!(remove(&dir.path, &spec, "Junhao").is_err());

        rename(&dir.path, &spec, "clone-1", "新名字").unwrap();
        assert_eq!(merged(&spec, &dir.path)[2].0.label, "新名字");

        remove(&dir.path, &spec, "clone-1").unwrap();
        assert!(!dir.path.join("voices/clone-1.wav").exists());
        assert_eq!(merged(&spec, &dir.path).len(), 2);
    }

    #[test]
    fn bad_audio_and_undeclared_plugin_are_rejected() {
        let dir = TempDir::new("reject");
        let src = dir.path.join("src.wav");
        write_reference_wav(&src);

        let undeclared = moss_spec(false);
        assert!(!clone_supported(&undeclared));
        assert!(add(&dir.path, &undeclared, "声音", &src).is_err());

        let spec = moss_spec(true);
        let bad = dir.path.join("bad.wav");
        write_bad_wav(&bad);
        let err = add(&dir.path, &spec, "声音", &bad).unwrap_err();
        assert!(err.contains("参考音频"), "unexpected: {err}");
        // 失败不留半截文件。
        assert_eq!(merged(&spec, &dir.path).len(), 2);
    }

    #[test]
    fn cloned_voice_cannot_shadow_builtin_id() {
        let dir = TempDir::new("shadow");
        let spec = moss_spec(true);
        let src = dir.path.join("src.wav");
        write_reference_wav(&src);
        // 手工写一条和内置撞 id 的条目，读的时候应被跳过。
        let voices_dir = dir.path.join("voices");
        std::fs::create_dir_all(&voices_dir).unwrap();
        std::fs::copy(&src, voices_dir.join("junhao.wav")).unwrap();
        std::fs::write(
            voices_dir.join("voices.json"),
            r#"{"version":1,"voices":[{"id":"junhao","label":"冒名","file":"junhao.wav"}]}"#,
        )
        .unwrap();
        assert_eq!(merged(&spec, &dir.path).len(), 2);
    }
}
