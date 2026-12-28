//! 图像 / 视频 / 语音识别 / 配音 / 文字识别模型的配置。
//!
//! 和提炼模型（`web::settings`）是同一种形状：用户从**自己已经配好的接入点**
//! 里选一个模型，没有推荐名单、没有默认值。区别有几个：
//!
//! 1. 这几类模型**不按对话协议筛选**：聊天协议只描述对话怎么说话，媒体接口
//!    是另一套形状（视频还有适配器）。唯一的例外是 Ollama 原生——它没有
//!    图像/视频生成接口，也没有语音转写/合成接口，存进去只会得到一条看不懂的
//!    404，所以在设置阶段就拒掉。能不能用最终由实际请求的返回说话。
//! 2. 视频**不在设置阶段按模型名/服务商筛查**。视频走通用的异步任务接口，
//!    其他厂商的模型也可能可用；「配了一个不兼容的模型」应该表现为「调用时给出
//!    清晰失败、对话照常回答」，而不是「设置页不让存」——后者会让用户以为是自己
//!    选错了接入点。
//! 3. 语音识别（[`MediaRole::Audio`]）、配音（[`MediaRole::Speech`]）和文字
//!    识别（[`MediaRole::Ocr`]）多一个 `verified` 标记：模型列表里没有的名字
//!    只能手动填，存下来时标「未验证」；它不影响工具是否出现，只影响设置页的
//!    提示。语音识别和配音还多一个协议项（[`AsrProtocol`]）：OpenAI 兼容的
//!    `/audio/transcriptions`、`/audio/speech` 不是每家都有（阿里云百炼的兼容模式
//!    两者都没有），DashScope 要走原生接口。图像/视频/文字识别没有这一项；
//!    对话协议只要不是 Ollama 原生都能选，实际接口形状由媒体适配层负责。
//! 4. 配音的来源、当前音色和「其他」角色音色已经挪到 `speech::config`，
//!    这里只留云端模型和协议（[`AsrProtocol`]）；本地配音插件不经过这一槽。
//!
//! 没配、接入点被删、Key 解不开、协议不对，一律解析成 `None`：媒体工具根本
//! 不会出现，对话模型直接回答。这正是「没有图像模型就走对话模型」那条约定。
//! 语音识别提供方另外要区分失败原因，所以有 [`resolve_detailed`]。

use crate::db::{self, EndpointRow};
use crate::domain::Protocol;
use crate::error::{fail, Result};
use crate::media::video_api::VideoApiKind;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

/// 五个用途。前端用它区分「设的是图像、视频、语音识别、配音还是文字识别」。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaRole {
    Image,
    Video,
    /// 语音输入（音频转写）。它不是对话模型的工具，但和图像/视频一样：
    /// 从接入点里选一个模型，配置只存一对。
    Audio,
    /// 配音（语音合成）。对话模型通过 `kivai_generate_speech` 调用它；
    /// 这里只记云端模型，本地插件和音色配置走 `speech` 模块。
    Speech,
    /// 云端文字识别：一个支持图片输入的对话模型。宿主把图片编码成
    /// data URL，按 OpenAI 兼容的 `/chat/completions` 发过去转写。
    /// 本机识别包仍走插件，不经过这一槽。
    Ocr,
}

impl MediaRole {
    /// 中文名，给报错和确认框用。
    pub fn label(self) -> &'static str {
        match self {
            MediaRole::Image => "图像",
            MediaRole::Video => "视频",
            MediaRole::Audio => "语音识别",
            MediaRole::Speech => "配音",
            MediaRole::Ocr => "文字识别",
        }
    }

    fn keys(self) -> (&'static str, &'static str) {
        match self {
            MediaRole::Image => ("media_image_endpoint", "media_image_model"),
            MediaRole::Video => ("media_video_endpoint", "media_video_model"),
            MediaRole::Audio => ("media_audio_endpoint", "media_audio_model"),
            MediaRole::Speech => ("media_speech_endpoint", "media_speech_model"),
            MediaRole::Ocr => ("media_ocr_endpoint", "media_ocr_model"),
        }
    }
}

/// 语音识别/配音/文字识别模型名是不是从接入点的模型列表里选出来的。
///
/// 只对 [`MediaRole::Audio`] / [`MediaRole::Speech`] / [`MediaRole::Ocr`]
/// 有意义：`/v1/models` 经常根本不列 ASR/TTS/视觉模型，所以允许手动填；
/// 填了列表里没有的名字就标「未验证」。图像/视频恒为 `true`。
const AUDIO_VERIFIED_KEY: &str = "media_audio_verified";
const SPEECH_VERIFIED_KEY: &str = "media_speech_verified";
const OCR_VERIFIED_KEY: &str = "media_ocr_verified";

/// 用户改过的媒体保存位置。空/不存在 = 用内置默认目录（数据目录下的 `media/`）。
///
/// 只存这一条路径；图片、视频、音频三个子目录由 `media::storage` 在它下面
/// 自己建（`images/<会话 id>` 等）。
const MEDIA_ROOT_KEY: &str = "media_root";

/// 读用户配置的媒体根。没配过、空串、读失败都返回 `None`（调用方回落默认）。
pub fn media_root(conn: &Connection) -> Result<Option<std::path::PathBuf>> {
    Ok(db::get_meta(conn, MEDIA_ROOT_KEY)?
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .map(std::path::PathBuf::from))
}

/// 存用户配置的媒体根。`None` = 清掉，回到内置默认目录。
pub fn set_media_root(conn: &Connection, path: Option<&str>) -> Result<()> {
    let raw = path.map(str::trim).filter(|p| !p.is_empty()).unwrap_or("");
    db::set_meta(conn, MEDIA_ROOT_KEY, raw)
}

/// 解析好的配音槽位。运行时拿着它决定工具出现、走哪种协议。
#[derive(Clone)]
pub struct SpeechProfile {
    pub media: ResolvedMedia,
    /// 用户选的协议偏好（`Auto` 时由 `media::speech` 按接入点域名判断）。
    pub protocol: AsrProtocol,
}

/// 云端语音用哪种接口协议。**只有语音识别和配音有这一项**：图像/视频仍只认
/// OpenAI 兼容。
///
/// 2026-11-08 起加：OpenAI 兼容的 `/audio/transcriptions` 是事实标准，但不是每家
/// 都实现（阿里云百炼的兼容模式就没有这个路由，404）。2026-11-24 起配音也一样：
/// 百炼兼容模式没有 `/audio/speech`，TTS 模型只走自家的原生接口（旧 Qwen3-TTS 走
/// `multimodal-generation`，Qwen-Audio TTS 走 `audio/tts/SpeechSynthesizer`）。
/// 所以要能把同一对「接入点 + 模型」按两种协议发出去。`Auto` 按接入点域名判断，
/// 用户也可以在设置页显式指定。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AsrProtocol {
    /// 自动：`*.aliyuncs.com` 和 `*.qianwenaiapi.com`（Token Plan）走 DashScope 原生，其余走 OpenAI 兼容。
    #[default]
    Auto,
    /// OpenAI 兼容的 `POST /v1/audio/transcriptions`（multipart）。
    OpenAi,
    /// DashScope 原生（配音按模型家族分 `multimodal-generation` / `audio/tts/SpeechSynthesizer`）。
    DashScope,
}

impl AsrProtocol {
    fn wire(self) -> &'static str {
        match self {
            AsrProtocol::Auto => "auto",
            AsrProtocol::OpenAi => "openai",
            AsrProtocol::DashScope => "dashscope",
        }
    }
}

const AUDIO_PROTOCOL_KEY: &str = "media_audio_protocol";
const SPEECH_PROTOCOL_KEY: &str = "media_speech_protocol";

/// 存着的语音协议。缺省、写坏、老库没有这个键，一律按 `Auto`。
pub fn audio_protocol(conn: &Connection) -> AsrProtocol {
    match db::get_meta(conn, AUDIO_PROTOCOL_KEY)
        .ok()
        .flatten()
        .as_deref()
    {
        Some("openai") => AsrProtocol::OpenAi,
        Some("dashscope") => AsrProtocol::DashScope,
        _ => AsrProtocol::Auto,
    }
}

/// 记下语音协议。和模型配置分开存：清掉模型不该把用户选的协议也忘了。
pub fn set_audio_protocol(conn: &Connection, protocol: AsrProtocol) -> Result<()> {
    db::set_meta(conn, AUDIO_PROTOCOL_KEY, protocol.wire())
}

/// 存着的配音协议。缺省、写坏、老库没有这个键，一律按 `Auto`。
///
/// 和语音识别的协议分开存：两边可能接的是不同厂商（比如识别用百炼、配音用
/// 硅基流动），不能让一个下拉框改掉另一个。
pub fn speech_protocol(conn: &Connection) -> AsrProtocol {
    match db::get_meta(conn, SPEECH_PROTOCOL_KEY)
        .ok()
        .flatten()
        .as_deref()
    {
        Some("openai") => AsrProtocol::OpenAi,
        Some("dashscope") => AsrProtocol::DashScope,
        _ => AsrProtocol::Auto,
    }
}

/// 记下配音协议。和模型配置、音色配置分开存：清掉模型不会忘掉用户选的协议。
pub fn set_speech_protocol(conn: &Connection, protocol: AsrProtocol) -> Result<()> {
    db::set_meta(conn, SPEECH_PROTOCOL_KEY, protocol.wire())
}

/// 媒体模型能不能接在这个对话协议上。
///
/// 判据只写这一处：`set`（保存）、`resolve_detailed`（运行期解析）、
/// `snapshot`（设置页回显）都调它，别再各写一份。
pub fn allows_media(protocol: Protocol) -> bool {
    // Ollama 原生是 NDJSON 的 `/api/chat`，没有 `/images`、`/videos`、
    // `/audio` 这些接口。其余协议背后都是 HTTP 服务商，媒体接口有没有
    // 由服务商决定，调用时会给出清晰失败。
    protocol != Protocol::Ollama
}

/// 设置里存着的那一对。缺一半就当作没配。
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub endpoint_id: String,
    pub model: String,
}

/// 解析好的媒体模型。**明文 Key 只活在这里**，不落库、不进日志。
#[derive(Clone)]
pub struct ResolvedMedia {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 确认框上要写「发往哪个接入点」，所以把名字也带上。
    pub endpoint_label: String,
    /// 本地 / 云端。语音要据此决定「要不要 Key」和隐私文案（上传 vs 发往本机）。
    pub endpoint_kind: crate::domain::EndpointKind,
    /// 语音协议偏好。图像/视频用不到，恒为 `Auto`。
    pub asr_protocol: AsrProtocol,
    /// 视频接口适配器。只在视频生成工具里用；声明优先，没声明时按模型名/
    /// 接入点域名推断，再认不出来就是通用异步视频。
    pub video_api: VideoApiKind,
}

pub fn config(conn: &Connection, role: MediaRole) -> Option<Config> {
    let (key_endpoint, key_model) = role.keys();
    let endpoint_id = db::get_meta(conn, key_endpoint).ok().flatten()?;
    let model = db::get_meta(conn, key_model).ok().flatten()?;
    if endpoint_id.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    Some(Config {
        endpoint_id,
        model,
    })
}

/// 记下语音识别/配音/文字识别模型名是不是从列表里选的。只由设置命令在保存
/// 模型时调用。图像/视频没有这个标记，传进来直接 no-op。
pub fn set_verified(conn: &Connection, role: MediaRole, verified: bool) -> Result<()> {
    let key = match role {
        MediaRole::Audio => AUDIO_VERIFIED_KEY,
        MediaRole::Speech => SPEECH_VERIFIED_KEY,
        MediaRole::Ocr => OCR_VERIFIED_KEY,
        _ => return Ok(()),
    };
    db::set_meta(conn, key, if verified { "1" } else { "0" })
}

/// 存一对配置。`endpoint_id` / `model` 任一为空 = 清掉这个用途。
pub fn set(
    conn: &Connection,
    role: MediaRole,
    endpoint_id: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    let (key_endpoint, key_model) = role.keys();
    match (endpoint_id, model) {
        (Some(id), Some(model)) if !id.trim().is_empty() && !model.trim().is_empty() => {
            let id = id.trim();
            let row = db::get_endpoint(conn, id)?.ok_or_else(|| {
                crate::error::KivaiError::Msg(
                    "这个 AI 模型已经不存在了，刷新一下再选。".into(),
                )
            })?;
            if !allows_media(row.protocol) {
                return fail(format!(
                    "{}模型不能接在 Ollama 原生接入点上（当前选的是 {}）。\
                     换一个 HTTP 服务商的接入点。",
                    role.label(),
                    row.protocol.label()
                ));
            }
            db::set_meta(conn, key_endpoint, id)?;
            db::set_meta(conn, key_model, model.trim())?;
        }
        _ => {
            db::set_meta(conn, key_endpoint, "")?;
            db::set_meta(conn, key_model, "")?;
        }
    }
    Ok(())
}

/// 解析失败的原因。和 [`resolve`] 的 `None` 是同一套判据，只是把原因留下，
/// 给语音设置页的「详情」显示。**判据只在这里写一次**，别在调用方另写一份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    NotConfigured,
    EndpointGone,
    /// 接入点是 Ollama 原生协议，没有媒体接口。
    Protocol,
    /// 存着的 Key 解不开（DPAPI 换了用户/机器，或数据坏了）。
    Key,
    /// 读库本身失败。正常情况下不会出现。
    Db(String),
}

impl ResolveError {
    /// 直接给用户看的一句话。
    pub fn reason(&self) -> String {
        match self {
            ResolveError::NotConfigured => "还没有选择模型".into(),
            ResolveError::EndpointGone => "接入点已经不存在了".into(),
            ResolveError::Protocol => "接入点是 Ollama 原生协议，不能用于媒体模型".into(),
            ResolveError::Key => "接入点保存的 Key 解不开".into(),
            ResolveError::Db(e) => format!("读取配置失败：{e}"),
        }
    }
}

/// 把配置解析成能直接发请求的东西，并保留失败原因。
///
/// 语音提供方需要「为什么不可用」；媒体工具只关心「有没有」。
pub fn resolve_detailed(
    conn: &Connection,
    role: MediaRole,
) -> std::result::Result<ResolvedMedia, ResolveError> {
    let cfg = config(conn, role).ok_or(ResolveError::NotConfigured)?;
    let row = db::get_endpoint(conn, &cfg.endpoint_id)
        .map_err(|e| ResolveError::Db(e.to_string()))?
        .ok_or(ResolveError::EndpointGone)?;
    if !allows_media(row.protocol) {
        return Err(ResolveError::Protocol);
    }
    let api_key = if row.api_key_enc.is_empty() {
        String::new()
    } else {
        crate::dpapi::unprotect(&row.api_key_enc).map_err(|_| ResolveError::Key)?
    };
    Ok(from_row(row, cfg.model, api_key, audio_protocol(conn)))
}

/// 把配置解析成能直接发请求的东西。
///
/// 接入点被删、协议是 Ollama 原生、Key 解不开，都返回 `None`。调用方据此决定
/// 「工具根本不出现」——不会拿半个配置去试探。
pub fn resolve(conn: &Connection, role: MediaRole) -> Option<ResolvedMedia> {
    match resolve_detailed(conn, role) {
        Ok(resolved) => Some(resolved),
        Err(ResolveError::Key) => {
            eprintln!("[kivai] {}模型的 Key 解不开", role.label());
            None
        }
        Err(_) => None,
    }
}

/// 带失败原因的配音配置。设置页的提供方列表和试听都要能显示「为什么不可用」。
pub fn speech_profile_detailed(
    conn: &Connection,
) -> std::result::Result<SpeechProfile, ResolveError> {
    let media = resolve_detailed(conn, MediaRole::Speech)?;
    Ok(SpeechProfile {
        media,
        protocol: speech_protocol(conn),
    })
}

fn from_row(
    row: EndpointRow,
    model: String,
    api_key: String,
    asr_protocol: AsrProtocol,
) -> ResolvedMedia {
    // `models.yml` 里这个模型条目可以写 `videoApi: agnes`；界面保存服务商时
    // 不认识这个字段，`model_config` 会按模型 id 把它从库里带回来。
    let declared = row
        .models
        .iter()
        .find(|m| m.id == model)
        .and_then(|m| m.video_api.as_deref());
    let video_api = VideoApiKind::resolve(declared, &model, &row.base_url);
    ResolvedMedia {
        base_url: row.base_url,
        api_key,
        model,
        endpoint_label: row.label,
        endpoint_kind: row.kind,
        asr_protocol,
        video_api,
    }
}

// ─────────────────────────── 给界面看的 ───────────────────────────

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MediaState {
    /// `null` = 没配（图像生成交给对话模型自己——也就是它根本没有这个工具）。
    pub image: Option<MediaModelInfo>,
    /// `null` = 没配（视频工具不会出现）。
    pub video: Option<MediaModelInfo>,
    /// `null` = 没配（语音提供方里不会出现云端选项）。
    pub audio: Option<MediaModelInfo>,
    /// 云端文字识别（支持看图的对话模型）。`null` = 没配（识别提供方里
    /// 不会出现云端选项）。
    pub ocr: Option<MediaModelInfo>,
    /// 配音槽位。**始终存在**：模型没配时音色清单仍可预先维护。
    pub speech: SpeechState,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SpeechState {
    /// `null` = 没配（云端配音提供方不可用）。
    pub model: Option<MediaModelInfo>,
    /// 配音的接口协议偏好。模型没配时也能先选好。
    pub protocol: AsrProtocol,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MediaModelInfo {
    pub endpoint_id: String,
    pub endpoint_label: String,
    pub model: String,
    /// 语音识别/配音/文字识别专用：`false` = 手动填的名字不在接入点的模型
    /// 列表里，没验证过。图像/视频恒为 `true`。
    pub verified: bool,
    /// 语音识别专用：云端转写用哪种协议。其余用途没有这一项（序列化成 `null`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asr_protocol: Option<AsrProtocol>,
}

/// 界面拿到的「当前生效的是哪个接入点的哪个模型」。
///
/// 接入点被删掉、或者协议被改成 Ollama 之后必须变回 `null`，而不是继续显示
/// 一个已经调不通的名字。`resolve` 的判据和这里保持一致（都走
/// [`allows_media`]），否则会出现「设置页显示已配置，实际工具不出现」这种对不上的情况。
pub fn snapshot(conn: &Connection) -> Result<MediaState> {
    let endpoints = db::list_endpoints(conn)?;
    // 缺省 true：老配置没这个键，按「从列表里选的」算。
    let audio_verified = db::get_meta(conn, AUDIO_VERIFIED_KEY)
        .ok()
        .flatten()
        .as_deref()
        != Some("0");
    let speech_verified = db::get_meta(conn, SPEECH_VERIFIED_KEY)
        .ok()
        .flatten()
        .as_deref()
        != Some("0");
    let ocr_verified = db::get_meta(conn, OCR_VERIFIED_KEY)
        .ok()
        .flatten()
        .as_deref()
        != Some("0");
    let asr_protocol = audio_protocol(conn);
    let pick = |role: MediaRole| {
        config(conn, role).and_then(|cfg| {
            let ep = endpoints
                .iter()
                .find(|e| e.id == cfg.endpoint_id && allows_media(e.protocol))?;
            let verified = match role {
                MediaRole::Audio => audio_verified,
                MediaRole::Speech => speech_verified,
                MediaRole::Ocr => ocr_verified,
                _ => true,
            };
            Some(MediaModelInfo {
                endpoint_id: ep.id.clone(),
                endpoint_label: ep.label.clone(),
                model: cfg.model,
                verified,
                asr_protocol: (role == MediaRole::Audio).then_some(asr_protocol),
            })
        })
    };
    Ok(MediaState {
        image: pick(MediaRole::Image),
        video: pick(MediaRole::Video),
        audio: pick(MediaRole::Audio),
        ocr: pick(MediaRole::Ocr),
        speech: SpeechState {
            model: pick(MediaRole::Speech),
            protocol: speech_protocol(conn),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::EndpointKind;
    use std::path::PathBuf;

    struct TempDb {
        db: PathBuf,
    }
    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-media-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self { db: dir.join("kivai.db") }
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            if let Some(dir) = self.db.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn add_endpoint(conn: &Connection, id: &str, protocol: Protocol) {
        db::upsert_endpoint(
            conn,
            id,
            EndpointKind::Cloud,
            "测试",
            "https://api.example.com/v1",
            protocol,
            None,
        )
        .unwrap();
    }

    #[test]
    fn no_config_means_no_tools() {
        let t = TempDb::new("no-config");
        let conn = db::open(&t.db).unwrap();
        assert!(config(&conn, MediaRole::Image).is_none());
        assert!(config(&conn, MediaRole::Video).is_none());
        assert!(config(&conn, MediaRole::Audio).is_none());
        assert!(config(&conn, MediaRole::Speech).is_none());
        assert!(resolve(&conn, MediaRole::Image).is_none());
        assert_eq!(
            resolve_detailed(&conn, MediaRole::Audio).err().unwrap(),
            ResolveError::NotConfigured
        );
        assert_eq!(
            speech_profile_detailed(&conn).err().unwrap(),
            ResolveError::NotConfigured
        );
        let snap = snapshot(&conn).unwrap();
        assert!(snap.image.is_none());
        assert!(snap.video.is_none());
        assert!(snap.audio.is_none());
        assert!(snap.ocr.is_none());
        assert!(snap.speech.model.is_none());
    }

    /// 云端文字识别和语音、图像各存各的；手动填的模型名也能记住「未验证」。
    #[test]
    fn ocr_is_independent_and_remembers_verification() {
        let t = TempDb::new("ocr");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);

        set(&conn, MediaRole::Ocr, Some("ep1"), Some("qwen-vl-max")).unwrap();
        let snap = snapshot(&conn).unwrap();
        assert_eq!(snap.ocr.as_ref().unwrap().model, "qwen-vl-max");
        assert!(snap.ocr.as_ref().unwrap().verified);
        assert!(snap.audio.is_none());
        assert!(snap.speech.model.is_none());

        set_verified(&conn, MediaRole::Ocr, false).unwrap();
        assert!(!snapshot(&conn).unwrap().ocr.unwrap().verified);

        set(&conn, MediaRole::Ocr, None, None).unwrap();
        assert!(snapshot(&conn).unwrap().ocr.is_none());
    }

    #[test]
    fn image_and_video_are_independent() {
        let t = TempDb::new("independent");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);

        set(&conn, MediaRole::Image, Some("ep1"), Some("agnes-image-2.1-flash")).unwrap();
        let snap = snapshot(&conn).unwrap();
        assert_eq!(snap.image.as_ref().unwrap().model, "agnes-image-2.1-flash");
        assert!(snap.video.is_none());

        set(&conn, MediaRole::Video, Some("ep1"), Some("agnes-video-v2.0")).unwrap();
        set(&conn, MediaRole::Image, None, None).unwrap();
        let snap = snapshot(&conn).unwrap();
        assert!(snap.image.is_none());
        assert_eq!(snap.video.as_ref().unwrap().model, "agnes-video-v2.0");
    }

    #[test]
    fn ollama_endpoints_are_refused_for_media() {
        let t = TempDb::new("ollama");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "local", Protocol::Ollama);
        let err = set(&conn, MediaRole::Image, Some("local"), Some("flux")).unwrap_err();
        assert!(err.to_string().contains("Ollama"));
    }

    /// 对话协议和媒体接口分开：方舟是 Responses 协议，但 Seedance 走
    /// `/api/v3/contents/generations/tasks`，应该能直接选。
    #[test]
    fn responses_endpoints_can_host_video_models() {
        let t = TempDb::new("responses-video");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ark", Protocol::OpenAiResponses);
        set(
            &conn,
            MediaRole::Video,
            Some("ark"),
            Some("doubao-seedance-2-0-260128"),
        )
        .unwrap();

        let resolved = resolve(&conn, MediaRole::Video).unwrap();
        assert_eq!(resolved.video_api, VideoApiKind::Seedance);
        let snap = snapshot(&conn).unwrap();
        assert_eq!(snap.video.unwrap().endpoint_id, "ark");
    }

    /// 设置阶段不按模型名/服务商拦视频：任何服务商的模型都能存，能不能跑由调用决定。
    #[test]
    fn video_settings_do_not_guess_the_vendor() {
        let t = TempDb::new("video-vendor");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);
        set(&conn, MediaRole::Video, Some("ep1"), Some("some-video-model")).unwrap();
        assert_eq!(
            snapshot(&conn).unwrap().video.unwrap().model,
            "some-video-model"
        );
    }

    #[test]
    fn a_missing_endpoint_is_refused() {
        let t = TempDb::new("missing");
        let conn = db::open(&t.db).unwrap();
        assert!(set(&conn, MediaRole::Image, Some("nope"), Some("m")).is_err());
    }

    #[test]
    fn audio_is_independent_and_remembers_verification() {
        let t = TempDb::new("audio");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);

        set(&conn, MediaRole::Audio, Some("ep1"), Some("whisper-1")).unwrap();
        let snap = snapshot(&conn).unwrap();
        assert_eq!(snap.audio.as_ref().unwrap().model, "whisper-1");
        assert!(snap.audio.as_ref().unwrap().verified);
        assert!(snap.image.is_none());
        assert!(snap.video.is_none());

        db::set_meta(&conn, AUDIO_VERIFIED_KEY, "0").unwrap();
        assert!(!snapshot(&conn).unwrap().audio.unwrap().verified);

        set(&conn, MediaRole::Audio, None, None).unwrap();
        assert!(snapshot(&conn).unwrap().audio.is_none());
    }

    #[test]
    fn resolve_detailed_keeps_the_reason() {
        let t = TempDb::new("resolve-reason");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);
        set(&conn, MediaRole::Audio, Some("ep1"), Some("whisper-1")).unwrap();
        assert_eq!(
            resolve_detailed(&conn, MediaRole::Audio)
                .unwrap()
                .endpoint_kind,
            EndpointKind::Cloud
        );

        db::delete_endpoint(&conn, "ep1").unwrap();
        assert_eq!(
            resolve_detailed(&conn, MediaRole::Audio).err().unwrap(),
            ResolveError::EndpointGone
        );

        add_endpoint(&conn, "ollama", Protocol::Ollama);
        db::set_meta(&conn, "media_audio_endpoint", "ollama").unwrap();
        db::set_meta(&conn, "media_audio_model", "whisper").unwrap();
        assert_eq!(
            resolve_detailed(&conn, MediaRole::Audio).err().unwrap(),
            ResolveError::Protocol
        );
    }

    /// 接入点被删掉（或协议被改掉）之后，界面必须变回 `null`，`resolve` 也必须
    /// 跟着失效——两条判据不能各说各的。
    #[test]
    fn snapshot_and_resolve_follow_the_endpoint() {
        let t = TempDb::new("gone");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);
        set(&conn, MediaRole::Image, Some("ep1"), Some("m")).unwrap();
        assert!(resolve(&conn, MediaRole::Image).is_some());

        db::delete_endpoint(&conn, "ep1").unwrap();
        assert!(snapshot(&conn).unwrap().image.is_none());
        assert!(resolve(&conn, MediaRole::Image).is_none());
    }

    /// 语音协议：默认自动，写进去能读回来；只有语音那一格带协议。
    #[test]
    fn audio_protocol_defaults_to_auto_and_is_audio_only() {
        let t = TempDb::new("asr-protocol");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);
        set(&conn, MediaRole::Image, Some("ep1"), Some("img")).unwrap();
        set(&conn, MediaRole::Audio, Some("ep1"), Some("fun-asr-flash")).unwrap();

        assert_eq!(audio_protocol(&conn), AsrProtocol::Auto);
        let snap = snapshot(&conn).unwrap();
        assert_eq!(
            snap.audio.as_ref().unwrap().asr_protocol,
            Some(AsrProtocol::Auto)
        );
        assert!(snap.image.as_ref().unwrap().asr_protocol.is_none());

        set_audio_protocol(&conn, AsrProtocol::DashScope).unwrap();
        assert_eq!(audio_protocol(&conn), AsrProtocol::DashScope);
        assert_eq!(
            snapshot(&conn).unwrap().audio.unwrap().asr_protocol,
            Some(AsrProtocol::DashScope)
        );
        // 清掉模型不该丢掉协议。
        set(&conn, MediaRole::Audio, None, None).unwrap();
        assert_eq!(audio_protocol(&conn), AsrProtocol::DashScope);
        assert_eq!(
            resolve_detailed(&conn, MediaRole::Audio).err().unwrap(),
            ResolveError::NotConfigured
        );
    }

    /// 配音协议和语音识别协议各存各的：两边可能接不同厂商，不能互相覆盖。
    #[test]
    fn speech_protocol_is_separate_from_asr_protocol() {
        let t = TempDb::new("tts-protocol");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);
        set(&conn, MediaRole::Speech, Some("ep1"), Some("qwen3-tts-flash")).unwrap();

        assert_eq!(speech_protocol(&conn), AsrProtocol::Auto);
        assert_eq!(snapshot(&conn).unwrap().speech.protocol, AsrProtocol::Auto);
        assert_eq!(
            speech_profile_detailed(&conn).unwrap().protocol,
            AsrProtocol::Auto
        );

        set_speech_protocol(&conn, AsrProtocol::DashScope).unwrap();
        assert_eq!(speech_protocol(&conn), AsrProtocol::DashScope);
        assert_eq!(
            snapshot(&conn).unwrap().speech.protocol,
            AsrProtocol::DashScope
        );
        assert_eq!(audio_protocol(&conn), AsrProtocol::Auto);
        // 清掉模型不该丢掉协议。
        set(&conn, MediaRole::Speech, None, None).unwrap();
        assert_eq!(speech_protocol(&conn), AsrProtocol::DashScope);
        assert_eq!(
            speech_profile_detailed(&conn).err().unwrap(),
            ResolveError::NotConfigured
        );
    }

    /// 老库里可能留着一条指向 Ollama 接入点的媒体配置（比如接入点协议被改过）。
    /// 设置命令会拒绝新的这种配置，但读的时候也必须当作「没配」。
    #[test]
    fn a_non_openai_endpoint_is_invisible_even_if_stored() {
        let t = TempDb::new("stored-ollama");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "local", Protocol::Ollama);
        db::set_meta(&conn, "media_image_endpoint", "local").unwrap();
        db::set_meta(&conn, "media_image_model", "flux").unwrap();
        assert!(snapshot(&conn).unwrap().image.is_none());
        assert!(resolve(&conn, MediaRole::Image).is_none());
    }

    #[test]
    fn speech_is_independent_and_remembers_verification() {
        let t = TempDb::new("speech");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", Protocol::OpenAi);

        set(&conn, MediaRole::Speech, Some("ep1"), Some("tts-1")).unwrap();
        let snap = snapshot(&conn).unwrap();
        assert_eq!(snap.speech.model.as_ref().unwrap().model, "tts-1");
        assert!(snap.speech.model.as_ref().unwrap().verified);
        assert!(snap.speech.model.as_ref().unwrap().asr_protocol.is_none());
        assert!(snap.image.is_none());
        assert!(snap.video.is_none());
        assert!(snap.audio.is_none());

        set_verified(&conn, MediaRole::Speech, false).unwrap();
        assert!(!snapshot(&conn).unwrap().speech.model.unwrap().verified);
        // 语音识别那格的 verified 不受影响。
        set(&conn, MediaRole::Audio, Some("ep1"), Some("whisper-1")).unwrap();
        assert!(snapshot(&conn).unwrap().audio.unwrap().verified);

        set(&conn, MediaRole::Speech, None, None).unwrap();
        assert!(snapshot(&conn).unwrap().speech.model.is_none());
    }

}
