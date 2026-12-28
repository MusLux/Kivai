//! 配音提供方目录与「当前音色」解析。
//!
//! 统一处理云端和本地插件：界面状态、试听、`kivai_generate_speech` 走的都是
//! 这里同一套规则，避免「设置页显示一个音色、工具用了另一个」。
//!
//! 规则回顾：
//! - `Auto { voice: None }`：当前提供方的默认音色（云端没有默认就报错）；
//! - `Auto { voice: Some(v) }`：云端保留手填/透传，本地必须匹配插件清单，缺失
//!   回退该插件默认音色并提示；
//! - `Saved { entry_id }`：始终按条目的 provider + voice，提供方不可用直接报错，
//!   不静默换；
//! - 当前提供方偏好不可用时：云端优先，其次第一个可用本地插件，并带原因；
//! - 工具显式传 `provider` / `role` / `voice` 时不再看当前音色。

use super::config::{CurrentVoice, SavedVoice, SpeechConfig};
use crate::deep::extension::manifest::TtsSpec;
use crate::media::settings::SpeechProfile;
use crate::media::speech::{self, SpeechFormat};
use serde::Serialize;
use std::path::PathBuf;

/// 目录/报错里最多列多少条音色。
const VOICE_LIST_LIMIT: usize = 30;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TtsVoiceInfo {
    pub id: String,
    pub label: String,
    pub default: bool,
    /// 用户导入的克隆音色（存在插件包 `voices/` 里），可改名、可删除。
    pub cloned: bool,
}

/// 给界面看的提供方状态。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechProviderStatus {
    /// `cloud` 或扩展 id。
    pub id: String,
    /// `cloud` / `localPlugin`。
    pub kind: String,
    pub name: String,
    /// 云端：`接入点名 · 模型`；本地为 `null`。
    pub detail: Option<String>,
    pub endpoint_kind: Option<crate::domain::EndpointKind>,
    pub extension_id: Option<String>,
    pub available: bool,
    pub reason: String,
    pub active: bool,
    pub voices: Vec<TtsVoiceInfo>,
    /// 插件清单声明了 `tts.voiceClone: true`（界面显示「克隆音色」入口）。
    pub voice_clone: bool,
    pub supports_speed: bool,
    pub max_chars: usize,
    /// 实际能输出的格式说明，例如 `WAV` 或 `MP3 / WAV`。
    pub output_format: String,
}

#[derive(Clone)]
pub enum SpeechBackend {
    Cloud(SpeechProfile),
    Local {
        key: String,
        spec: TtsSpec,
        root: PathBuf,
    },
    Unavailable,
}

#[derive(Clone)]
pub struct HubProvider {
    pub status: SpeechProviderStatus,
    pub backend: SpeechBackend,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ResolvedSource {
    /// 当前音色，跟随当前提供方。
    Current,
    /// 当前音色固定到「其他」里的角色条目。
    Saved,
    /// 工具显式指定的 `role`。
    Role,
    /// 工具显式指定的 `provider` 默认音色。
    Provider,
    /// 工具显式指定的 `provider + voice` 或只给 `voice`。
    Voice,
}

impl ResolvedSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Current => "当前音色",
            Self::Saved => "当前固定角色",
            Self::Role => "指定角色",
            Self::Provider => "提供方默认音色",
            Self::Voice => "指定音色",
        }
    }
}

/// 解析后的有效提供方 + 音色。试听、工具确认框、执行都以它为准。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedVoice {
    pub provider_id: String,
    pub provider_name: String,
    pub provider_kind: String,
    /// 云端为 `接入点名 · 模型`；本地为空（提供方名本身就是插件名，不再重复）。
    pub target: String,
    pub provider_detail: Option<String>,
    pub voice: String,
    pub voice_label: Option<String>,
    /// 「其他」里的角色名（固定条目或 `role` 命中时）。
    pub role: Option<String>,
    pub source: ResolvedSource,
    pub source_label: String,
    pub warnings: Vec<String>,
    pub max_chars: usize,
    pub speed_supported: bool,
    /// 是否只能输出 WAV（本地或 DashScope 旧 TTS）。
    pub forced_wav: bool,
    /// 请求 mp3 被改成 WAV 时写进结果的说明；云端旧行为保持安静。
    pub wav_note: Option<String>,
}

impl ResolvedVoice {
    /// 按提供方能力决定实际输出格式，并把降级说明返回给调用方。
    pub fn resolve_format(&self, requested: SpeechFormat) -> (SpeechFormat, Option<String>) {
        if self.forced_wav {
            let note = if requested == SpeechFormat::Mp3 {
                self.wav_note.clone()
            } else {
                None
            };
            (SpeechFormat::Wav, note)
        } else {
            (requested, None)
        }
    }

    /// 一次合成里要带给用户/模型看的全部提示（解析提示 + 格式降级）。
    pub fn warnings_with(&self, extra: Option<String>) -> Vec<String> {
        let mut out = self.warnings.clone();
        if let Some(extra) = extra {
            if !out.contains(&extra) {
                out.push(extra);
            }
        }
        out
    }
}

pub fn provider_display(provider: &HubProvider) -> String {
    match &provider.status.detail {
        Some(detail) => format!("{}（{detail}）", provider.status.name),
        None => provider.status.name.clone(),
    }
}

pub fn find_provider<'a>(
    providers: &'a [HubProvider],
    id: &str,
) -> Option<&'a HubProvider> {
    providers.iter().find(|p| p.status.id == id)
}

/// 按 id（大小写不敏感）或显示名查找用户传入的 `provider`。
pub fn find_provider_ref<'a>(
    providers: &'a [HubProvider],
    raw: &str,
) -> Option<&'a HubProvider> {
    let raw = raw.trim();
    providers
        .iter()
        .find(|p| p.status.id.eq_ignore_ascii_case(raw))
        .or_else(|| providers.iter().find(|p| p.status.name.eq_ignore_ascii_case(raw)))
}

/// 选出生效的「当前提供方」：显式偏好可用就用它；否则云端优先，其次第一个
/// 可用本地插件。返回 `(active_id, 回退警告)`。
pub fn select_active(
    providers: &[HubProvider],
    preference: Option<&str>,
) -> (Option<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let fallback = || -> Option<String> {
        providers
            .iter()
            .find(|p| p.status.kind == "cloud" && p.status.available)
            .or_else(|| providers.iter().find(|p| p.status.available))
            .map(|p| p.status.id.clone())
    };
    match preference.map(str::trim).filter(|p| !p.is_empty()) {
        None => (fallback(), warnings),
        Some(pref) => {
            if let Some(provider) = find_provider(providers, pref) {
                if provider.status.available {
                    return (Some(provider.status.id.clone()), warnings);
                }
                let name = provider_display(provider);
                let reason = if provider.status.reason.trim().is_empty() {
                    "当前不可用".to_string()
                } else {
                    provider.status.reason.clone()
                };
                match fallback() {
                    Some(next) => {
                        let next_name = find_provider(providers, &next)
                            .map(provider_display)
                            .unwrap_or_else(|| next.clone());
                        warnings.push(format!(
                            "选择的配音提供方「{name}」不可用（{reason}），已临时改用「{next_name}」。"
                        ));
                        (Some(next), warnings)
                    }
                    None => {
                        warnings.push(format!(
                            "选择的配音提供方「{name}」不可用（{reason}），而且没有其他可用的配音提供方。"
                        ));
                        (None, warnings)
                    }
                }
            } else {
                match fallback() {
                    Some(next) => {
                        let next_name = find_provider(providers, &next)
                            .map(provider_display)
                            .unwrap_or_else(|| next.clone());
                        warnings.push(format!(
                            "选择的配音提供方「{pref}」已经不存在了，已改用「{next_name}」。"
                        ));
                        (Some(next), warnings)
                    }
                    None => {
                        warnings.push(format!(
                            "选择的配音提供方「{pref}」已经不存在了，而且没有其他可用的配音提供方。"
                        ));
                        (None, warnings)
                    }
                }
            }
        }
    }
}

fn same_voice_text(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn provider_unavailable_reason(provider: &HubProvider) -> String {
    if provider.status.reason.trim().is_empty() {
        "当前不可用".to_string()
    } else {
        provider.status.reason.clone()
    }
}

fn provider_unavailable_message(provider: &HubProvider) -> String {
    format!(
        "配音提供方「{}」当前不可用：{}",
        provider_display(provider),
        provider_unavailable_reason(provider)
    )
}

/// 云端：把名字/参数对上「其他」里的云端条目就归一化，否则原样透传。
fn normalize_cloud(provider: &HubProvider, raw: &str, cfg: &SpeechConfig) -> (String, Option<String>) {
    if let Some(entry) = cfg.saved.iter().find(|entry| {
        entry.provider == provider.status.id
            && (same_voice_text(&entry.label, raw) || same_voice_text(&entry.voice, raw))
    }) {
        return (entry.voice.clone(), Some(entry.label.clone()));
    }
    (raw.trim().to_string(), None)
}

/// 本地：必须命中该提供方的音色（内置或克隆，id 或 label），返回归一化后的 `(id, label)`。
fn match_manifest(voices: &[(crate::deep::extension::manifest::TtsVoice, bool)], raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    voices
        .iter()
        .map(|(v, _)| v)
        .find(|v| v.id.eq_ignore_ascii_case(raw))
        .or_else(|| voices.iter().map(|(v, _)| v).find(|v| v.label.trim() == raw))
        .map(|v| (v.id.clone(), v.label.clone()))
}

fn local_voices(spec: &TtsSpec, root: &std::path::Path) -> Vec<(crate::deep::extension::manifest::TtsVoice, bool)> {
    super::voice_store::merged(spec, root)
}

fn default_local_voice(spec: &TtsSpec) -> (String, String) {
    spec.voices()
        .iter()
        .find(|v| v.default)
        .or_else(|| spec.voices().first())
        .map(|v| (v.id.clone(), v.label.clone()))
        .unwrap_or_else(|| ("default".into(), "默认".into()))
}

/// 本地：显式音色必须命中清单，或命中该提供方「其他」里的条目且其 voice 仍在
/// 清单里。返回 `(voice, label)`。
fn resolve_local_explicit(
    provider: &HubProvider,
    spec: &TtsSpec,
    root: &std::path::Path,
    raw: &str,
    cfg: &SpeechConfig,
) -> Result<(String, Option<String>), String> {
    let voices = local_voices(spec, root);
    if let Some((id, label)) = match_manifest(&voices, raw) {
        return Ok((id, Some(label)));
    }
    if let Some(entry) = cfg.saved.iter().find(|entry| {
        entry.provider == provider.status.id
            && (same_voice_text(&entry.label, raw) || same_voice_text(&entry.voice, raw))
    }) {
        if let Some((id, _label)) = match_manifest(&voices, &entry.voice) {
            return Ok((id, Some(entry.label.clone())));
        }
    }
    Err(format!(
        "音色「{}」不在配音提供方「{}」里。",
        raw.trim(),
        provider_display(provider)
    ))
}

/// 按提供方默认音色解析。云端没有默认音色，需要调用方显式给 voice/role。
fn resolve_default_voice(
    provider: &HubProvider,
    spec: Option<&TtsSpec>,
) -> Result<(String, Option<String>), String> {
    match (provider.backend.clone(), spec) {
        (SpeechBackend::Local { spec, .. }, _) => {
            let (id, label) = default_local_voice(&spec);
            Ok((id, Some(label)))
        }
        _ => Err(format!(
            "配音提供方「{}」没有默认音色。请同时传 voice（或 role 指定「其他」里的角色音色），\
             或者在「设置 → AI模型 → 配音」里把当前音色设为它。",
            provider_display(provider)
        )),
    }
}

fn with_provider(
    provider: &HubProvider,
    voice: String,
    voice_label: Option<String>,
    role: Option<String>,
    source: ResolvedSource,
    warnings: Vec<String>,
) -> ResolvedVoice {
    let forced_wav = match &provider.backend {
        SpeechBackend::Cloud(profile) => super::cloud::forces_wav(profile),
        SpeechBackend::Local { .. } => true,
        SpeechBackend::Unavailable => false,
    };
    let wav_note = match &provider.backend {
        SpeechBackend::Local { .. } => Some("本地配音只输出 WAV，已按 WAV 保存。".to_string()),
        _ => None,
    };
    let max_chars = match &provider.backend {
        SpeechBackend::Cloud(profile) => super::cloud::max_chars_for(profile),
        SpeechBackend::Local { spec, .. } => {
            let _ = spec;
            speech::MAX_SPEECH_CHARS
        }
        SpeechBackend::Unavailable => speech::MAX_SPEECH_CHARS,
    };
    let speed_supported = match &provider.backend {
        SpeechBackend::Cloud(profile) => super::cloud::supports_speed(profile),
        SpeechBackend::Local { .. } => true,
        SpeechBackend::Unavailable => false,
    };
    ResolvedVoice {
        provider_id: provider.status.id.clone(),
        provider_name: provider.status.name.clone(),
        provider_kind: provider.status.kind.clone(),
        target: provider.status.detail.clone().unwrap_or_default(),
        provider_detail: provider.status.detail.clone(),
        voice,
        voice_label,
        role,
        source,
        source_label: source.label().to_string(),
        warnings,
        max_chars,
        speed_supported,
        forced_wav,
        wav_note,
    }
}

/// 按「当前音色」配置解析。
pub fn resolve_current(
    providers: &[HubProvider],
    active_id: Option<&str>,
    active_warnings: &[String],
    cfg: &SpeechConfig,
) -> Result<ResolvedVoice, String> {
    match &cfg.current {
        CurrentVoice::Saved { entry_id } => {
            let entry = cfg
                .saved
                .iter()
                .find(|entry| entry.id == *entry_id)
                .ok_or_else(|| {
                    "当前音色固定的角色条目已经不在「其他」里了，请到「设置 → AI模型 → 配音」重新选择当前音色。".to_string()
                })?;
            let provider = find_provider(providers, &entry.provider).ok_or_else(|| {
                format!(
                    "当前音色固定的角色「{}」属于提供方「{}」，但该提供方已经不存在了。请到「设置 → AI模型 → 配音」重新选择当前音色。",
                    entry.label, entry.provider
                )
            })?;
            if !provider.status.available {
                return Err(format!(
                    "当前音色固定的角色「{}」属于「{}」，但该提供方当前不可用：{}",
                    entry.label,
                    provider_display(provider),
                    provider_unavailable_reason(provider)
                ));
            }
            let (voice, voice_label) = resolve_saved_entry_voice(provider, entry)?;
            Ok(with_provider(
                provider,
                voice,
                voice_label,
                Some(entry.label.clone()),
                ResolvedSource::Saved,
                Vec::new(),
            ))
        }
        CurrentVoice::Auto { voice } => {
            let provider = active_id
                .and_then(|id| find_provider(providers, id))
                .filter(|p| p.status.available)
                .ok_or_else(|| {
                    let mut msg = "当前没有可用的配音提供方。".to_string();
                    if !active_warnings.is_empty() {
                        msg.push('\n');
                        msg.push_str(&active_warnings.join("\n"));
                    }
                    msg
                })?;
            let mut warnings = active_warnings.to_vec();
            let (voice, voice_label) = match &provider.backend {
                SpeechBackend::Local { spec, root, .. } => match voice.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    Some(raw) => match match_manifest(&local_voices(spec, root), raw) {
                        Some((id, label)) => (id, Some(label)),
                        None => {
                            let (id, label) = default_local_voice(spec);
                            warnings.push(format!(
                                "当前音色「{raw}」不在本地配音插件「{}」的音色里，已回退到默认音色「{label}」。",
                                provider.status.name
                            ));
                            (id, Some(label))
                        }
                    },
                    None => {
                        let (id, label) = default_local_voice(spec);
                        (id, Some(label))
                    }
                },
                SpeechBackend::Cloud(profile) => match voice.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    Some(raw) => {
                        let _ = profile;
                        normalize_cloud(provider, raw, cfg)
                    }
                    None => {
                        return Err(format!(
                            "云端配音「{}」没有默认音色。请到「设置 → AI模型 → 配音」设置当前音色，\
                             或者这次调用里传 voice / role。",
                            provider_display(provider)
                        ));
                    }
                },
                SpeechBackend::Unavailable => {
                    return Err(provider_unavailable_message(provider));
                }
            };
            Ok(with_provider(
                provider,
                voice,
                voice_label,
                None,
                ResolvedSource::Current,
                warnings,
            ))
        }
    }
}

fn resolve_saved_entry_voice(
    provider: &HubProvider,
    entry: &SavedVoice,
) -> Result<(String, Option<String>), String> {
    match &provider.backend {
        SpeechBackend::Local { spec, root, .. } => match match_manifest(&local_voices(spec, root), &entry.voice) {
            Some((id, _label)) => Ok((id, None)),
            None => Err(format!(
                "角色「{}」的音色「{}」在本地配音插件「{}」里已经不存在了。请到「设置 → AI模型 → 配音」修改这条音色，或重新选择当前音色。",
                entry.label, entry.voice, provider.status.name
            )),
        },
        SpeechBackend::Cloud(_) => Ok((entry.voice.clone(), None)),
        SpeechBackend::Unavailable => Err(provider_unavailable_message(provider)),
    }
}

/// 工具/试听显式给 `provider` 时解析它（提供方不可用直接报错，不回落）。
fn explicit_provider<'a>(
    providers: &'a [HubProvider],
    raw: &str,
) -> Result<&'a HubProvider, String> {
    let provider = find_provider_ref(providers, raw).ok_or_else(|| {
        format!(
            "没有叫「{}」的配音提供方。可用提供方：{}。",
            raw.trim(),
            providers
                .iter()
                .map(|p| format!("{}（{}）", p.status.name, p.status.id))
                .collect::<Vec<_>>()
                .join("、")
        )
    })?;
    if !provider.status.available {
        return Err(provider_unavailable_message(provider));
    }
    Ok(provider)
}

fn resolve_explicit_voice(
    providers: &[HubProvider],
    provider: &HubProvider,
    raw: &str,
    cfg: &SpeechConfig,
) -> Result<(String, Option<String>), String> {
    match &provider.backend {
        SpeechBackend::Local { spec, root, .. } => resolve_local_explicit(provider, spec, root, raw, cfg),
        SpeechBackend::Cloud(_) => {
            // 角色名/音色属于别的提供方时，别把名字原样透传给云端模型——
            // 云端会拿它当官方音色 id，得到一个含义不明的 400。
            if let Some(entry) = cfg.saved.iter().find(|entry| {
                entry.provider != provider.status.id
                    && (same_voice_text(&entry.label, raw) || same_voice_text(&entry.voice, raw))
            }) {
                let owner = providers
                    .iter()
                    .find(|p| p.status.id == entry.provider)
                    .map(provider_display)
                    .unwrap_or_else(|| entry.provider.clone());
                return Err(format!(
                    "「{}」是提供方「{}」的角色/音色，不是「{}」的音色。\
                     跨提供方请用 role 指定角色，或同时传 provider + voice。",
                    raw.trim(),
                    owner,
                    provider_display(provider)
                ));
            }
            Ok(normalize_cloud(provider, raw, cfg))
        }
        SpeechBackend::Unavailable => Err(provider_unavailable_message(provider)),
    }
}

/// 工具/试听显式选择。参数都已 trim，空串按 `None` 处理。
pub fn resolve_selection(
    providers: &[HubProvider],
    active_id: Option<&str>,
    active_warnings: &[String],
    cfg: &SpeechConfig,
    provider_arg: Option<&str>,
    role_arg: Option<&str>,
    voice_arg: Option<&str>,
) -> Result<ResolvedVoice, String> {
    let provider_arg = provider_arg.map(str::trim).filter(|v| !v.is_empty());
    let role_arg = role_arg.map(str::trim).filter(|v| !v.is_empty());
    let voice_arg = voice_arg.map(str::trim).filter(|v| !v.is_empty());

    if provider_arg.is_none() && role_arg.is_none() && voice_arg.is_none() {
        return resolve_current(providers, active_id, active_warnings, cfg);
    }

    if let Some(role) = role_arg {
        let provider_filter = match provider_arg {
            Some(raw) => Some(explicit_provider(providers, raw)?),
            None => None,
        };
        let mut matches: Vec<&SavedVoice> = cfg
            .saved
            .iter()
            .filter(|entry| same_voice_text(&entry.label, role))
            .filter(|entry| {
                provider_filter
                    .map(|p| entry.provider == p.status.id)
                    .unwrap_or(true)
            })
            .collect();
        if matches.is_empty() {
            let mut msg = match provider_filter {
                Some(p) => format!(
                    "配音提供方「{}」下没有叫「{role}」的角色。",
                    provider_display(p)
                ),
                None => format!("「其他」里没有叫「{role}」的角色。"),
            };
            msg.push_str(&catalog_hint(providers, cfg, None));
            return Err(msg);
        }
        if matches.len() > 1 {
            let mut msg = format!("角色「{role}」在多个配音提供方下都有，请同时传 provider 指定一个：");
            for entry in matches.drain(..) {
                let name = find_provider(providers, &entry.provider)
                    .map(provider_display)
                    .unwrap_or_else(|| entry.provider.clone());
                msg.push_str(&format!("\n- {}：{} → {}", name, entry.label, entry.voice));
            }
            msg.push_str("\n也可以改用 provider + voice 直接指定。");
            return Err(msg);
        }
        let entry = matches[0];
        let provider = find_provider(providers, &entry.provider).ok_or_else(|| {
            format!(
                "角色「{}」属于提供方「{}」，但该提供方已经不存在了。",
                entry.label, entry.provider
            )
        })?;
        if !provider.status.available {
            return Err(format!(
                "角色「{}」属于「{}」，但该提供方当前不可用：{}",
                entry.label,
                provider_display(provider),
                provider_unavailable_reason(provider)
            ));
        }
        if let Some(raw_voice) = voice_arg {
            if !same_voice_text(raw_voice, &entry.voice)
                && !same_voice_text(raw_voice, &entry.label)
            {
                return Err(format!(
                    "role「{role}」固定使用提供方「{}」的音色「{}」，和同时传入的 voice「{raw_voice}」冲突。\
                     去掉 voice，或者改用 provider + voice 直接指定。",
                    provider_display(provider),
                    entry.voice
                ));
            }
        }
        let (voice, voice_label) = resolve_saved_entry_voice(provider, entry)?;
        return Ok(with_provider(
            provider,
            voice,
            voice_label,
            Some(entry.label.clone()),
            ResolvedSource::Role,
            Vec::new(),
        ));
    }

    if let Some(raw_provider) = provider_arg {
        let provider = explicit_provider(providers, raw_provider)?;
        let (voice, voice_label, source) = match voice_arg {
            Some(raw_voice) => {
                let (v, l) = resolve_explicit_voice(providers, provider, raw_voice, cfg)
                    .map_err(|err| format!("{err}{}", catalog_hint(providers, cfg, None)))?;
                (v, l, ResolvedSource::Voice)
            }
            None => match &provider.backend {
                SpeechBackend::Local { spec, .. } => {
                    let (v, l) = resolve_default_voice(provider, Some(spec))?;
                    (v, l, ResolvedSource::Provider)
                }
                _ => {
                    let (v, l) = resolve_default_voice(provider, None)?;
                    (v, l, ResolvedSource::Provider)
                }
            },
        };
        return Ok(with_provider(
            provider,
            voice,
            voice_label,
            None,
            source,
            Vec::new(),
        ));
    }

    // 只给 voice：按当前提供方解析。当前音色固定到「其他」里的角色时，
    // 当前提供方就是那个角色所属的提供方（和设置页显示的「当前提供方」一致），
    // 不是单独的提供方偏好。
    let current = resolve_current(providers, active_id, active_warnings, cfg)
        .map_err(|err| format!("{err}{}", catalog_hint(providers, cfg, None)))?;
    let provider = find_provider(providers, &current.provider_id).ok_or_else(|| {
        format!(
            "当前配音提供方「{}」已经不存在了。{}",
            current.provider_name,
            catalog_hint(providers, cfg, None)
        )
    })?;
    let raw_voice = voice_arg.unwrap_or_default();
    let warnings = match &cfg.current {
        CurrentVoice::Auto { .. } => active_warnings.to_vec(),
        CurrentVoice::Saved { .. } => Vec::new(),
    };
    let (voice, voice_label) = resolve_explicit_voice(providers, provider, raw_voice, cfg)
        .map_err(|err| format!("{err}{}", catalog_hint(providers, cfg, None)))?;
    Ok(with_provider(
        provider,
        voice,
        voice_label,
        None,
        ResolvedSource::Voice,
        warnings,
    ))
}

/// 给模型看的「按提供方分组的可用角色/音色」提示（截断，不刷屏）。
pub fn catalog_hint(
    providers: &[HubProvider],
    cfg: &SpeechConfig,
    error_prefix: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some(prefix) = error_prefix {
        out.push_str(prefix);
        out.push('\n');
    }
    out.push_str("可用的配音角色/音色（按提供方分组）：");
    let mut shown = 0usize;
    let mut truncated = false;
    let mut any_group = false;
    for provider in providers {
        if !provider.status.available && !cfg.saved.iter().any(|e| e.provider == provider.status.id) {
            continue;
        }
        let mut items: Vec<(String, String)> = Vec::new();
        for v in &provider.status.voices {
            items.push((v.label.clone(), v.id.clone()));
        }
        for entry in cfg.saved.iter().filter(|e| e.provider == provider.status.id) {
            // 同一个音色 id 可以挂多个角色名（如 小明/小红 都用 default），
            // 只跳过角色名也相同的完全重复项，别把角色别名吞掉。
            if !items.iter().any(|(label, voice)| {
                label == &entry.label && voice.eq_ignore_ascii_case(&entry.voice)
            }) {
                items.push((entry.label.clone(), entry.voice.clone()));
            }
        }
        if items.is_empty() {
            continue;
        }
        any_group = true;
        let suffix = if provider.status.available {
            String::new()
        } else {
            format!("，不可用：{}", provider.status.reason)
        };
        let mut line = format!("\n- {}：", provider_display(provider));
        let mut first = true;
        for (label, voice) in items {
            if shown >= VOICE_LIST_LIMIT {
                truncated = true;
                break;
            }
            if !first {
                line.push_str("；");
            }
            line.push_str(&format!("{label} → {voice}"));
            first = false;
            shown += 1;
        }
        if !first {
            out.push_str(&line);
            out.push_str(&format!("{suffix}"));
        }
        if truncated {
            break;
        }
    }
    if !any_group {
        out.push_str("\n（「其他」里还没有保存角色音色，也没有可用的本地配音音色）");
    }
    if truncated {
        out.push_str(&format!("\n（还有更多，只列出前 {VOICE_LIST_LIMIT} 条）"));
    }
    out.push_str(
        "\n请改用 role 指定角色名，或同时传 provider + voice；都不传则使用当前音色。",
    );
    out
}

/// 状态里「当前音色」的解析结果，供设置页显示有效提供方、音色和警告。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedView {
    pub ok: bool,
    pub provider_id: Option<String>,
    pub provider_name: Option<String>,
    pub provider_kind: Option<String>,
    pub target: Option<String>,
    pub voice: Option<String>,
    pub voice_label: Option<String>,
    pub role: Option<String>,
    pub source_label: Option<String>,
    pub warnings: Vec<String>,
    /// 解析失败时的原因（没有可用提供方、云端没有默认音色、固定角色失效等）。
    pub error: Option<String>,
}

impl ResolvedView {
    pub fn from_result(result: &Result<ResolvedVoice, String>) -> Self {
        match result {
            Ok(resolved) => Self {
                ok: true,
                provider_id: Some(resolved.provider_id.clone()),
                provider_name: Some(resolved.provider_name.clone()),
                provider_kind: Some(resolved.provider_kind.clone()),
                target: Some(resolved.target.clone()),
                voice: Some(resolved.voice.clone()),
                voice_label: resolved.voice_label.clone(),
                role: resolved.role.clone(),
                source_label: Some(resolved.source_label.clone()),
                warnings: resolved.warnings.clone(),
                error: None,
            },
            Err(error) => Self {
                ok: false,
                provider_id: None,
                provider_name: None,
                provider_kind: None,
                target: None,
                voice: None,
                voice_label: None,
                role: None,
                source_label: None,
                warnings: Vec::new(),
                error: Some(error.clone()),
            },
        }
    }
}
