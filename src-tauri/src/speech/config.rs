//! 配音配置（v2）：当前提供方、当前音色、「其他」里的角色音色。
//!
//! 云端模型/协议仍留在 `media::settings`；这里只管「用哪个提供方的哪个音色」。
//! 旧版 `media_speech_voices`（平铺的 `defaultVoice + voices`）第一次读到时就地
//! 迁移成 v2（`provider = cloud` 的 saved 条目 + `Auto` 当前音色）；旧 key 保留，
//! 但 v2 存在后不再读，所以迁移是幂等的。

use crate::db;
use crate::error::{fail, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const META_KEY: &str = "media_speech_config";
/// 旧版音色配置。迁移后保留原值，不再读。
pub const LEGACY_VOICES_KEY: &str = "media_speech_voices";
pub const CLOUD_PROVIDER_ID: &str = "cloud";
pub const MAX_SAVED_VOICES: usize = 200;
const VERSION: u32 = 2;

/// 当前音色怎么选。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CurrentVoice {
    /// 跟随当前提供方：`voice` 为空用该提供方默认音色；有值时空端按原样透传，
    /// 本地插件必须能匹配清单（解析层负责，缺失时回退默认并提示）。
    Auto {
        #[serde(default)]
        voice: Option<String>,
    },
    /// 固定到「其他」里的某条角色音色，始终按条目的 provider + voice 走。
    Saved {
        #[serde(rename = "entryId")]
        entry_id: String,
    },
}

impl Default for CurrentVoice {
    fn default() -> Self {
        CurrentVoice::Auto { voice: None }
    }
}

/// 「其他」里的一条：角色名 + 音色，归属一个提供方。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SavedVoice {
    pub id: String,
    pub provider: String,
    /// 角色名。
    pub label: String,
    /// 实际传给提供方的音色（云端 voice 参数 / 本地插件音色 id）。
    pub voice: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SpeechConfig {
    pub version: u32,
    /// 用户显式选的提供方偏好；`None` = 自动回落。
    pub provider: Option<String>,
    pub current: CurrentVoice,
    pub saved: Vec<SavedVoice>,
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            version: VERSION,
            provider: None,
            current: CurrentVoice::default(),
            saved: Vec::new(),
        }
    }
}

/// 读配置；旧配置只在 v2 不存在时迁移一次。
pub fn load(conn: &Connection) -> Result<SpeechConfig> {
    let raw = db::get_meta(conn, META_KEY)?;
    if let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) {
        return Ok(parse_v2(&raw));
    }
    let mut cfg = migrate_legacy(conn)?;
    write(conn, &cfg)?;
    // 返回前再 clean 一次，保证内存里的版本和落盘一致。
    cfg = parse_v2(
        &db::get_meta(conn, META_KEY)?
            .filter(|raw| !raw.trim().is_empty())
            .unwrap_or_else(|| "{}".into()),
    );
    Ok(cfg)
}

fn parse_v2(raw: &str) -> SpeechConfig {
    let Ok(mut cfg) = serde_json::from_str::<SpeechConfig>(raw) else {
        return SpeechConfig::default();
    };
    if cfg.version != VERSION {
        return SpeechConfig::default();
    }
    cfg.provider = cfg
        .provider
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    cfg.saved = clean_saved(cfg.saved);
    match &cfg.current {
        CurrentVoice::Auto { voice } => {
            if voice.as_deref().map(str::trim).unwrap_or("").is_empty() {
                cfg.current = CurrentVoice::Auto { voice: None };
            }
        }
        CurrentVoice::Saved { entry_id } => {
            if entry_id.trim().is_empty() {
                cfg.current = CurrentVoice::Auto { voice: None };
            }
        }
    }
    cfg
}

fn write(conn: &Connection, cfg: &SpeechConfig) -> Result<()> {
    let json = serde_json::to_string(cfg)
        .map_err(|e| crate::error::KivaiError::Msg(format!("保存配音配置失败：{e}")))?;
    db::set_meta(conn, META_KEY, &json)
}

/// 旧配置结构，只用于迁移。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacySettings {
    default_voice: Option<String>,
    voices: Vec<LegacyVoice>,
}

impl Default for LegacySettings {
    fn default() -> Self {
        Self {
            default_voice: None,
            voices: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyVoice {
    label: String,
    id: String,
}

fn migrate_legacy(conn: &Connection) -> Result<SpeechConfig> {
    let legacy = db::get_meta(conn, LEGACY_VOICES_KEY)?
        .filter(|raw| !raw.trim().is_empty())
        .and_then(|raw| serde_json::from_str::<LegacySettings>(&raw).ok())
        .unwrap_or_default();
    let default_voice = legacy
        .default_voice
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let mut saved = Vec::new();
    let mut seen_voice = std::collections::HashSet::new();
    let mut seen_label = std::collections::HashSet::new();
    for item in legacy.voices {
        let voice = item.id.trim();
        if voice.is_empty() {
            continue;
        }
        let label = item.label.trim();
        let label = if label.is_empty() { voice } else { label };
        if !seen_voice.insert(voice.to_string()) || !seen_label.insert(label.to_string()) {
            continue;
        }
        saved.push(SavedVoice {
            id: stable_id(CLOUD_PROVIDER_ID, label, voice),
            provider: CLOUD_PROVIDER_ID.into(),
            label: label.to_string(),
            voice: voice.to_string(),
        });
        if saved.len() >= MAX_SAVED_VOICES {
            break;
        }
    }
    Ok(SpeechConfig {
        version: VERSION,
        provider: None,
        current: CurrentVoice::Auto {
            voice: default_voice,
        },
        saved,
    })
}

fn stable_id(provider: &str, label: &str, voice: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(provider.as_bytes());
    hasher.update([0]);
    hasher.update(label.as_bytes());
    hasher.update([0]);
    hasher.update(voice.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 6];
    bytes.copy_from_slice(&digest[..6]);
    format!("v-{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// 读档时清理：去空白、丢空项、按 `(provider, voice)` 和 `(provider, label)` 去重。
fn clean_saved(items: Vec<SavedVoice>) -> Vec<SavedVoice> {
    let mut out = Vec::new();
    let mut seen_voice = std::collections::HashSet::new();
    let mut seen_label = std::collections::HashSet::new();
    let mut seen_id = std::collections::HashSet::new();
    for item in items {
        let provider = item.provider.trim();
        let voice = item.voice.trim();
        let id = item.id.trim();
        if provider.is_empty() || voice.is_empty() || id.is_empty() {
            continue;
        }
        let label = item.label.trim();
        let label = if label.is_empty() { voice } else { label };
        let key_voice = (provider.to_lowercase(), voice.to_lowercase());
        let key_label = (provider.to_lowercase(), label.to_lowercase());
        if !seen_id.insert(id.to_string())
            || !seen_voice.insert(key_voice)
            || !seen_label.insert(key_label)
        {
            continue;
        }
        out.push(SavedVoice {
            id: id.to_string(),
            provider: provider.to_string(),
            label: label.to_string(),
            voice: voice.to_string(),
        });
        if out.len() >= MAX_SAVED_VOICES {
            break;
        }
    }
    out
}

/// 记当前提供方偏好。`None` / 空 = 恢复自动回落。
pub fn set_provider(conn: &Connection, provider: Option<&str>) -> Result<()> {
    let mut cfg = load(conn)?;
    cfg.provider = provider
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    write(conn, &cfg)
}

/// 记当前音色。`Saved` 的条目必须存在；`Auto` 的 voice 会 trim。
pub fn set_current(conn: &Connection, mut current: CurrentVoice) -> Result<()> {
    let mut cfg = load(conn)?;
    match &mut current {
        CurrentVoice::Auto { voice } => {
            *voice = voice
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
        }
        CurrentVoice::Saved { entry_id } => {
            let id = entry_id.trim().to_string();
            if !cfg.saved.iter().any(|entry| entry.id == id) {
                return fail("这个角色音色已经不在「其他」里了，请重新选择。");
            }
            *entry_id = id;
        }
    }
    cfg.current = current;
    write(conn, &cfg)
}

/// 新增或更新一条「其他」音色。`id = Some` 时必须已存在。
/// 返回实际写入的条目。
pub fn save_voice(
    conn: &Connection,
    id: Option<&str>,
    provider: &str,
    label: &str,
    voice: &str,
) -> Result<SavedVoice> {
    let provider = provider.trim();
    let voice = voice.trim();
    if provider.is_empty() {
        return fail("缺少提供方。");
    }
    if voice.is_empty() {
        return fail("音色不能为空。");
    }
    let label = label.trim();
    let label = if label.is_empty() { voice } else { label };
    let mut cfg = load(conn)?;

    let existing_idx = match id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => Some(
            cfg.saved
                .iter()
                .position(|entry| entry.id == id)
                .ok_or_else(|| {
                    crate::error::KivaiError::Msg("这条音色已经不在了，刷新一下再试。".into())
                })?,
        ),
        None => None,
    };

    let duplicate = |entries: &[SavedVoice], skip: Option<usize>| -> Option<String> {
        for (idx, entry) in entries.iter().enumerate() {
            if Some(idx) == skip {
                continue;
            }
            if entry.provider.eq_ignore_ascii_case(provider)
                && entry.voice.eq_ignore_ascii_case(voice)
            {
                return Some(format!(
                    "「{}」下已经有 voice 为「{voice}」的条目（角色「{}」）。",
                    provider, entry.label
                ));
            }
            if entry.label.eq_ignore_ascii_case(label) {
                return Some(format!("已经存在「{label}」角色了，请另外起一个名字！"));
            }
        }
        None
    };

    let saved = match existing_idx {
        Some(idx) => {
            if let Some(msg) = duplicate(&cfg.saved, Some(idx)) {
                return fail(msg);
            }
            let entry = &mut cfg.saved[idx];
            entry.provider = provider.to_string();
            entry.label = label.to_string();
            entry.voice = voice.to_string();
            entry.clone()
        }
        None => {
            if cfg.saved.len() >= MAX_SAVED_VOICES {
                return fail(format!("「其他」里的音色最多 {MAX_SAVED_VOICES} 条。"));
            }
            if let Some(msg) = duplicate(&cfg.saved, None) {
                return fail(msg);
            }
            let mut entry_id = stable_id(provider, label, voice);
            let mut n = 1;
            while cfg.saved.iter().any(|entry| entry.id == entry_id) {
                n += 1;
                entry_id = format!("{}-{n}", stable_id(provider, label, voice));
            }
            let entry = SavedVoice {
                id: entry_id,
                provider: provider.to_string(),
                label: label.to_string(),
                voice: voice.to_string(),
            };
            cfg.saved.push(entry.clone());
            entry
        }
    };
    write(conn, &cfg)?;
    Ok(saved)
}

/// 删一条「其他」音色。当前音色正固定到它时，自动回到 `Auto { voice: None }`。
pub fn remove_voice(conn: &Connection, id: &str) -> Result<()> {
    let mut cfg = load(conn)?;
    let id = id.trim();
    let before = cfg.saved.len();
    cfg.saved.retain(|entry| entry.id != id);
    if cfg.saved.len() == before {
        return fail("这条音色已经不在了，刷新一下再试。");
    }
    if matches!(&cfg.current, CurrentVoice::Saved { entry_id } if entry_id == id) {
        cfg.current = CurrentVoice::Auto { voice: None };
    }
    write(conn, &cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDb {
        db: PathBuf,
    }
    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-speech-cfg-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db: dir.join("kivai.db"),
            }
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            if let Some(dir) = self.db.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn migrates_legacy_once_and_keeps_legacy_key() {
        let t = TempDb::new("migrate");
        let conn = db::open(&t.db).unwrap();
        db::set_meta(
            &conn,
            LEGACY_VOICES_KEY,
            r#"{"defaultVoice":"Cherry","voices":[{"label":"晓晓","id":"Cherry"},{"label":"","id":"zh-CN-Yunxi"},{"label":"重复","id":"Cherry"}]}"#,
        )
        .unwrap();

        let cfg = load(&conn).unwrap();
        assert_eq!(cfg.version, 2);
        assert_eq!(
            cfg.current,
            CurrentVoice::Auto {
                voice: Some("Cherry".into())
            }
        );
        assert_eq!(cfg.saved.len(), 2);
        assert_eq!(cfg.saved[0].provider, "cloud");
        assert_eq!(cfg.saved[0].label, "晓晓");
        assert_eq!(cfg.saved[0].voice, "Cherry");
        assert_eq!(cfg.saved[1].label, "zh-CN-Yunxi");
        assert!(cfg.saved[0].id.starts_with("v-"));
        // 旧 key 保留。
        assert!(db::get_meta(&conn, LEGACY_VOICES_KEY).unwrap().is_some());
        // v2 已写入：再改旧 key 也不影响，迁移幂等。
        db::set_meta(&conn, LEGACY_VOICES_KEY, r#"{"defaultVoice":"Other"}"#).unwrap();
        let again = load(&conn).unwrap();
        assert_eq!(again, cfg);
    }

    #[test]
    fn auto_and_saved_semantics() {
        let t = TempDb::new("semantics");
        let conn = db::open(&t.db).unwrap();
        let entry = save_voice(&conn, None, "cloud", " 旁白 ", " Cherry ").unwrap();
        assert_eq!(entry.label, "旁白");
        assert_eq!(entry.voice, "Cherry");

        set_current(
            &conn,
            CurrentVoice::Saved {
                entry_id: entry.id.clone(),
            },
        )
        .unwrap();
        assert_eq!(
            load(&conn).unwrap().current,
            CurrentVoice::Saved {
                entry_id: entry.id.clone()
            }
        );
        // 不存在的条目拒绝。
        assert!(set_current(
            &conn,
            CurrentVoice::Saved {
                entry_id: "nope".into()
            }
        )
        .is_err());

        // 不同提供方允许同 voice，只要角色名不同。
        save_voice(&conn, None, "kivai_tts_matcha", "另一个", "default").unwrap();
        // 同提供方重复 voice / label 拒绝。
        assert!(save_voice(&conn, None, "cloud", "别的", "cherry").is_err());
        assert!(save_voice(&conn, None, "cloud", "旁白", "other").is_err());
        // 角色名全局唯一：换成别的提供方也不能重名。
        let err = save_voice(&conn, None, "kivai_tts_matcha", "旁白", "other")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "已经存在「旁白」角色了，请另外起一个名字！");

        // 删掉当前固定的条目后回到 Auto{None}。
        remove_voice(&conn, &entry.id).unwrap();
        assert_eq!(load(&conn).unwrap().current, CurrentVoice::Auto { voice: None });
        assert_eq!(load(&conn).unwrap().saved.len(), 1);

        set_provider(&conn, Some("  ")).unwrap();
        assert_eq!(load(&conn).unwrap().provider, None);
        set_provider(&conn, Some("kivai_tts_matcha")).unwrap();
        assert_eq!(
            load(&conn).unwrap().provider.as_deref(),
            Some("kivai_tts_matcha")
        );
    }

    #[test]
    fn corrupt_v2_reads_as_default() {
        let t = TempDb::new("corrupt");
        let conn = db::open(&t.db).unwrap();
        db::set_meta(&conn, META_KEY, "{坏掉的").unwrap();
        let cfg = load(&conn).unwrap();
        assert_eq!(cfg, SpeechConfig::default());
    }
}
