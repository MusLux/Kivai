//! 语音输入：把话筒里的声音转成文字。
//!
//! ## 边界
//!
//! - 本地语音插件是**普通扩展插件**（`built_in=false`），放在工作目录或关联
//!   目录里，和别的插件一样由扩展系统发现、授权、开关；不随安装包发布。
//! - 插件只提供模型文件（清单 `voice` 块），推理由宿主的 [`engine`] 跑。v1 的
//!   后端是 SenseVoiceSmall int8 ONNX，复用内置 embedding 那个全进程唯一的
//!   ONNX Runtime 环境。
//! - 录音只进内存，**任何时刻都不写磁盘**。本地识别不出网；云端（[`cloud`]）
//!   文件式模型在停止录音后整段上传一次，实时模型在录音期间边录边传。
//! - 本地提供方在录音中大约每秒把「已经录到的这一段」整段重识别一次，把临时
//!   文字实时写进输入框（[`VOICE_PARTIAL_EVENT`]）；停手后再做一次完整识别，
//!   以它为准（[`VOICE_TRANSCRIPT_EVENT`]）。临时结果不是逐字流，而是整段覆盖。
//! - 云端分两种：文件式模型（whisper、fun-asr 等）停止后整段上传一次，录音中
//!   没有预览；qwen 系列的实时模型（`qwen3-asr-flash-realtime` 等）走 [`realtime`]
//!   的 WebSocket，录音期间边传边出临时文字，效果和本地预览一致，而且只上传
//!   一路音频。fun-asr-realtime / paraformer-realtime 是另一套任务制协议，未接。
//! - 单次上限 30 秒，由 [`audio`] 在采集回调里封顶，前端倒计时只是提示。
//! - **主开关**（`voice_enabled`）默认关；关着时前端不显示话筒，后端也拒绝
//!   开始录音。开关只管界面和初始化，插件授权 `voice.input` 是另一道门。
//! - 没有可用提供方、但开关开着时，话筒仍然显示、只是禁用（由前端读
//!   [`VoiceStatus::available`]）；这不是错误。
//!
//! ## 和深度AI 的关系
//!
//! 本地语音插件走普通插件的规则：深度AI 总开关关着，插件不加载，话筒不可用。
//! 云端是**独立的宿主级提供方**，不走插件卡、不需要 `voice.input`，也不受
//! 深度AI 总开关影响；它的可用性只看 AI模型页里有没有配语音模型。
//!
//! ## 模型调用（文件转写）
//!
//! 语音提供方也是深度AI 工具 `kivai_transcribe_audio` 的后端
//! （[`file_transcribe`]）：模型读工作目录或聊天附件里的 WAV，拿回转写正文、
//! 音频质量数据和语音标签。提供方选择和语音输入**同一套**（[`active_service`]），
//! 但不受语音输入主开关影响；也不走 30 秒封顶（文件可以到 10 分钟，按
//! [`report::chunk_ranges`] 切段喂给同一个后端）。

pub mod audio;
pub mod cloud;
pub mod engine;
pub mod file_audio;
pub mod file_transcribe;
pub mod realtime;
pub mod report;
pub mod sensevoice;

use crate::db;
use crate::deep::extension::capability;
use crate::deep::extension::manifest::{Capability, VoiceSpec};
use crate::error::{KivaiError, Result};
use crate::state::AppState;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, State};

/// 状态变化（开始/停止/出错/可用性变化）发给界面。
pub const VOICE_STATE_EVENT: &str = "voice:state";
/// 一段识别完成。`text` 为空表示没听清，前端不要把空串插进输入框。
pub const VOICE_TRANSCRIPT_EVENT: &str = "voice:transcript";
/// 录音中的临时识别结果：整段覆盖上一次的临时文字，不追加。
pub const VOICE_PARTIAL_EVENT: &str = "voice:partial";

const MAX_RECORDING_MS: u64 = audio::MAX_SECONDS as u64 * 1000;
/// 实时预览的间隔。推理本身要花时间，实际节奏是「推理 + 这个间隔」，
/// 不会堆任务——一轮没跑完就不会有下一轮。
const PREVIEW_INTERVAL: Duration = Duration::from_millis(700);
/// 太短的一段不识别：半秒钟的噪声容易出乱码，等攒够再说。
const PREVIEW_MIN_MS: usize = 500;

/// 主开关。缺省（没有这个键）就是关；开过之后才写 `"1"`。
const META_ENABLED: &str = "voice_enabled";
/// 用户**显式选择**的提供方 id（`"cloud"` 或本地扩展 id）。自动回退不写这里，
/// 这样本地恢复后还能回到「默认本地」。
const META_ACTIVE_PROVIDER: &str = "voice_active_provider";
/// 云端提供方的固定 id。只有一个语音槽位，和图像/视频一致。
const CLOUD_PROVIDER_ID: &str = "cloud";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Recording,
    Transcribing,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Recording => "recording",
            Phase::Transcribing => "transcribing",
        }
    }
}

struct Inner {
    phase: Phase,
    started: Option<Instant>,
    capture: Option<audio::Capture>,
    /// 这一轮录音开始时定下的提供方 id。停止时按它识别，录音中途在设置里
    /// 换提供方不会把这一段换掉。
    recording_provider: Option<String>,
    last_error: Option<String>,
    /// 每次开始录音 +1。临时结果带着这个号，迟到的结果对不上就丢掉。
    recording_id: u64,
    /// 录音中的「边说边识别」线程。
    preview: Option<Preview>,
    /// 云端实时模型的 WebSocket 会话。和本地预览同一时段最多一个。
    stream: Option<realtime::StreamSession>,
    /// 自动回退到云端时只提示一次。用户显式选云端不经过这里。
    cloud_notice_shown: bool,
}

/// 一条实时预览线程。停止只置标志、不 join：它可能正卡在一次推理里，
/// 等它自己走到检查点退出，别让用户点「停止」时干等。
struct Preview {
    stop: Arc<AtomicBool>,
    /// 句柄只用来占着线程；停止时随 `Preview` 一起丢掉（丢弃即分离）。
    _thread: Option<std::thread::JoinHandle<()>>,
}

/// 进程内的语音状态。音频采集线程自己活着，这里只拿停止句柄。
///
/// 两个锁包在 `Arc` 里是为了能 clone 一份给深度AI 工具的后台线程
/// （[`file_transcribe::LocalTranscriber`]）：它们共用同一个引擎缓存，不重复
/// 载入 241 MB 的模型。
#[derive(Clone)]
pub struct VoiceManager {
    inner: Arc<Mutex<Inner>>,
    /// 已载入的推理会话。模型 241 MB，每次开录音都重新加载会等好几秒。
    /// 键 = 扩展 id + 清单哈希，清单一改旧会话自动作废。
    engine: Arc<Mutex<Option<CachedEngine>>>,
}

struct CachedEngine {
    key: String,
    engine: Box<dyn engine::VoiceEngine>,
}

impl Default for VoiceManager {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                phase: Phase::Idle,
                started: None,
                capture: None,
                recording_provider: None,
                last_error: None,
                recording_id: 0,
                preview: None,
                stream: None,
                cloud_notice_shown: false,
            })),
            engine: Arc::new(Mutex::new(None)),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl VoiceManager {
    fn phase(&self) -> (Phase, Option<Instant>, Option<String>, Option<String>) {
        let inner = lock(&self.inner);
        (
            inner.phase,
            inner.started,
            inner.recording_provider.clone(),
            inner.last_error.clone(),
        )
    }

    /// 这一轮录音开始时定下的提供方。停止识别时用它，而不是重新挑一个。
    fn recording_provider(&self) -> Option<String> {
        lock(&self.inner).recording_provider.clone()
    }

    /// 自动切云端时只提示一次。返回 `true` 表示这次该发提示。
    fn take_cloud_notice(&self) -> bool {
        let mut inner = lock(&self.inner);
        if inner.cloud_notice_shown {
            false
        } else {
            inner.cloud_notice_shown = true;
            true
        }
    }

    fn begin(&self, provider_id: String) -> Result<()> {
        let mut inner = lock(&self.inner);
        if inner.phase != Phase::Idle {
            return Err(KivaiError::Msg(match inner.phase {
                Phase::Recording => "已经在录音了。".into(),
                _ => "上一段语音还在识别，稍等一下。".into(),
            }));
        }
        let capture = audio::start().map_err(KivaiError::Msg)?;
        inner.capture = Some(capture);
        inner.phase = Phase::Recording;
        inner.started = Some(Instant::now());
        inner.recording_provider = Some(provider_id);
        inner.last_error = None;
        inner.recording_id = inner.recording_id.wrapping_add(1);
        Ok(())
    }

    fn take_capture(&self) -> Result<audio::Capture> {
        let capture = {
            let mut inner = lock(&self.inner);
            if inner.phase != Phase::Recording {
                return Err(KivaiError::Msg("现在没有在录音。".into()));
            }
            let capture = inner
                .capture
                .take()
                .ok_or_else(|| KivaiError::Msg("录音状态丢了，请重新点一下话筒。".into()))?;
            inner.phase = Phase::Transcribing;
            inner.started = None;
            capture
        };
        self.stop_preview();
        self.request_stream_stop();
        Ok(capture)
    }

    fn cancel(&self) -> bool {
        let capture = {
            let mut inner = lock(&self.inner);
            let capture = inner.capture.take();
            inner.phase = Phase::Idle;
            inner.started = None;
            inner.recording_provider = None;
            capture
        };
        self.stop_preview();
        // 取消 = 不识别：实时会话直接断掉，不 commit。
        self.discard_stream();
        if let Some(capture) = capture {
            let _ = capture.finish();
            true
        } else {
            false
        }
    }

    fn finish(&self, error: Option<String>) {
        {
            let mut inner = lock(&self.inner);
            inner.phase = Phase::Idle;
            inner.started = None;
            inner.capture = None;
            inner.recording_provider = None;
            inner.last_error = error;
        }
        self.stop_preview();
        // 正常路径 `voice_stop` 已经把会话取走等结果了；走到这里时还在的
        // 只可能是失败分支，没必要再让它收尾。
        self.discard_stream();
    }

    fn recording_id(&self) -> u64 {
        lock(&self.inner).recording_id
    }

    /// 开始「边说边识别」。`provider` 在开始时定下，录音中途不换提供方；
    /// 插件真被关掉的话，正式识别那一步会再解析一次并给出原因。
    ///
    /// 只有本地插件走这里；云端实时模型在 `voice_start` 里另开 WebSocket 会话，
    /// 文件式模型本来就没有预览。
    fn start_preview(&self, app: AppHandle, provider: ResolvedProvider) {
        // 云端不做实时预览；不可用的提供方根本不会走到这里。
        let ResolvedProvider {
            key,
            backend: ProviderBackend::Local { spec, root },
            ..
        } = provider
        else {
            return;
        };
        self.stop_preview();
        let stop = Arc::new(AtomicBool::new(false));
        let recording_id = self.recording_id();
        let thread = spawn_preview(app, key, spec, root, recording_id, Arc::clone(&stop));
        lock(&self.inner).preview = Some(Preview {
            stop,
            _thread: thread,
        });
    }

    fn stop_preview(&self) {
        let preview = lock(&self.inner).preview.take();
        if let Some(preview) = preview {
            preview.stop.store(true, Ordering::Relaxed);
            // 句柄丢弃即分离：线程会在下一次检查时退出。
        }
    }

    /// 抄一份当前音频（设备采样率）给预览线程。不在录音时返回 `None`。
    fn snapshot_audio(&self) -> Option<(Vec<f32>, u32, u64)> {
        let inner = lock(&self.inner);
        if inner.phase != Phase::Recording {
            return None;
        }
        let capture = inner.capture.as_ref()?;
        Some((
            capture.snapshot(),
            capture.sample_rate,
            inner.recording_id,
        ))
    }

    /// 实时会话用：只拿 `offset` 之后的新采样，不每次抄整段缓冲区。
    fn snapshot_since(&self, offset: usize) -> Option<(Vec<f32>, usize, u32)> {
        let inner = lock(&self.inner);
        if inner.phase != Phase::Recording {
            return None;
        }
        let capture = inner.capture.as_ref()?;
        let (tail, total) = capture.snapshot_since(offset);
        Some((tail, total, capture.sample_rate))
    }

    /// 开始云端实时会话。**阻塞到连上或失败**：连不上就让这次「开始录音」失败。
    fn start_stream(
        &self,
        app: AppHandle,
        config: &cloud::CloudConfig,
        recording_id: u64,
    ) -> std::result::Result<(), String> {
        self.discard_stream();
        let session = realtime::spawn(app, config, recording_id)?;
        lock(&self.inner).stream = Some(session);
        Ok(())
    }

    /// 停止时先让会话收尾（发最后一段、commit、finish），结果稍后取。
    fn request_stream_stop(&self) {
        if let Some(stream) = lock(&self.inner).stream.as_ref() {
            stream.request_stop();
        }
    }

    fn take_stream(&self) -> Option<realtime::StreamSession> {
        lock(&self.inner).stream.take()
    }

    fn discard_stream(&self) {
        if let Some(stream) = lock(&self.inner).stream.take() {
            stream.abort();
        }
    }

    /// 丢掉已载入的推理会话。用户在「刷新」时可能在磁盘上换了模型或词表，
    /// 缓存键只看清单哈希，看不到文件内容的变化。
    fn clear_engine(&self) {
        *lock(&self.engine) = None;
    }

    fn transcribe(
        &self,
        key: &str,
        spec: &VoiceSpec,
        root: &Path,
        samples: &[f32],
    ) -> std::result::Result<engine::VoiceResult, String> {
        let mut guard = lock(&self.engine);
        let matches = guard.as_ref().map(|cached| cached.key == key).unwrap_or(false);
        if !matches {
            *guard = None;
            let loaded = engine::load(
                spec,
                &root.join(&spec.model),
                &root.join(&spec.tokens),
            )?;
            *guard = Some(CachedEngine {
                key: key.to_string(),
                engine: loaded,
            });
        }
        guard
            .as_mut()
            .expect("刚载入过")
            .engine
            .transcribe(samples, spec)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceProviderStatus {
    /// 提供方 id。本地插件的 id 就是扩展 id；云端固定是 `"cloud"`。
    pub id: String,
    /// `localPlugin`（本地插件）或 `cloud`（宿主级云端提供方）。
    pub kind: String,
    pub name: String,
    /// 云端：`接入点名 · 模型`；本地为 `null`。
    pub detail: Option<String>,
    /// 云端：接入点本身是本机还是云端。隐私文案据此写「发往本机服务」还是
    /// 「上传」；本地插件为 `None`。
    pub endpoint_kind: Option<crate::domain::EndpointKind>,
    pub extension_id: Option<String>,
    pub available: bool,
    /// 云端实时模型：录音期间就边传边出字（输入框实时预览）；文件式模型为
    /// `false`，停止后整段上传一次。本地插件为 `false`（它自己走预览）。
    pub streaming: bool,
    /// 不可用时的原因，直接给界面显示。
    pub reason: String,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceStatus {
    /// 主开关。`false` 时前端不显示话筒；后端也拒绝开始录音。
    pub enabled: bool,
    pub available: bool,
    /// 开关关着，或没有可用提供方时的整体说明。
    pub reason: String,
    pub active_provider_id: Option<String>,
    pub providers: Vec<VoiceProviderStatus>,
    /// `idle` / `recording` / `transcribing`
    pub phase: String,
    /// 这一轮已经录了多少毫秒；不在录音时为 `null`。
    pub recording_ms: Option<u64>,
    pub max_recording_ms: u64,
    /// 这一轮录音的序号。临时结果带着同一个号，对不上就说明是上一轮的，丢掉。
    pub recording_id: u64,
    /// 上一次识别失败的原因，成功后清空。
    pub last_error: Option<String>,
    /// 自动回退到云端时的一次性提示。前端弹一次横幅即可。
    pub cloud_notice: Option<String>,
}

/// 录音过程中的临时识别结果。**整段覆盖**：前端用它替换上一次的临时文字，
/// 不要追加，否则同一句话会越滚越长。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePartial {
    pub text: String,
    pub recording_id: u64,
    /// 生成这条结果时已经录了多久，方便界面判断新鲜度。
    pub recording_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTranscript {
    pub text: String,
    pub provider_id: String,
    pub elapsed_ms: u64,
    /// 录音达到 30 秒上限，只识别了前 30 秒。
    pub truncated: bool,
}

/// 提供方背后到底怎么出文字。本地和云端在「最后一步」分叉，录音、30 秒封顶、
/// 事件、输入框这些都不变。
enum ProviderBackend {
    Local { spec: VoiceSpec, root: PathBuf },
    Cloud(cloud::CloudConfig),
    /// 状态行还在（详情要显示原因），但不能真的识别。
    Unavailable,
}

/// 设备采样率的原始采样 → 16 kHz 单声道，并按 30 秒封顶。
///
/// 取 `Vec` 而不是切片：重采样完就把原始数据放掉，30 秒 48 kHz 约 5.8 MB，
/// 留着会白占整个推理期间。
fn prepare_pcm(samples: Vec<f32>, sample_rate: u32) -> Vec<f32> {
    let mut pcm = audio::to_target_rate(&samples, sample_rate);
    drop(samples);
    let cap = audio::TARGET_RATE as usize * audio::MAX_SECONDS as usize;
    if pcm.len() > cap {
        pcm.truncate(cap);
    }
    pcm
}

/// 这个提供方是不是走实时 WebSocket。是的话 `voice_start` 要先把会话建起来。
fn realtime_config(provider: &ResolvedProvider) -> Option<cloud::CloudConfig> {
    match &provider.backend {
        ProviderBackend::Cloud(config) if cloud::supports_live_stream(&config.model) => {
            Some(config.clone())
        }
        _ => None,
    }
}

struct ResolvedProvider {
    /// 本地是「扩展 id + 清单哈希」；云端是接入点 + 模型。换了就失效。
    key: String,
    status: VoiceProviderStatus,
    backend: ProviderBackend,
}

/// 把本地语音插件读一遍。
///
/// 这里走和平常一样的扩展加载（`host::access_and_packages`）：关联 > 全局扩展
/// 目录 > 安装目录的优先级、移除名单、内置/用户包同权全都照旧。`built_in`
/// 不参与任何判断——语音包是用户自己的普通插件。
fn collect_local_providers(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<(Vec<ResolvedProvider>, String)> {
    let deep_on = state.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
    if !deep_on {
        return Ok((
            Vec::new(),
            "深度AI 已关闭：打开深度AI 后本地语音插件才会加载。".into(),
        ));
    }

    let ctx = crate::deep::extension::host::access_and_packages(state, session_id)?;
    let grants = state.with_db(|conn| capability::grants_for(conn, &ctx.packages))?;

    let mut out = Vec::new();
    for package in &ctx.packages {
        let Some(spec) = package.manifest.voice.clone() else {
            continue;
        };
        let enabled = ctx.enabled_plugins.contains(package.id());
        let granted = grants
            .get(package.id())
            .map(|set| set.contains(&Capability::VoiceInput))
            .unwrap_or(false);
        let model = package.root.join(&spec.model);
        let tokens = package.root.join(&spec.tokens);

        let (available, reason) = if !enabled {
            (false, "插件未开启".to_string())
        } else if !granted {
            (false, "还没有授权「语音输入」".to_string())
        } else if !model.is_file() {
            (false, format!("模型文件不存在：{}", model.display()))
        } else if !tokens.is_file() {
            (false, format!("词表文件不存在：{}", tokens.display()))
        } else {
            (true, String::new())
        };

        out.push(ResolvedProvider {
            key: format!("{}-{}", package.id(), package.manifest_hash),
            status: VoiceProviderStatus {
                id: package.id().to_string(),
                kind: "localPlugin".into(),
                name: package.manifest.name.clone(),
                detail: None,
                endpoint_kind: None,
                extension_id: Some(package.id().to_string()),
                available,
                streaming: false,
                reason,
                active: false,
            },
            backend: ProviderBackend::Local {
                spec,
                root: package.root.clone(),
            },
        });
    }

    let local_reason = if out.is_empty() {
        "还没有安装语音插件。到扩展面板添加语音插件包并开启后，话筒就能用了。".into()
    } else if out.iter().all(|provider| !provider.status.available) {
        out.iter()
            .find(|provider| !provider.status.reason.is_empty())
            .map(|provider| provider.status.reason.clone())
            .unwrap_or_else(|| "语音插件还没准备好。".into())
    } else {
        String::new()
    };

    Ok((out, local_reason))
}

/// 本地插件 + 云端提供方。云端那条**永远在列表最后**：自动回退时先找本地，
/// 只有当本地不可用才会落到云端。
fn collect_providers(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<(Vec<ResolvedProvider>, String)> {
    let (mut out, local_reason) = collect_local_providers(state, session_id)?;

    let availability = state.with_db(|conn| Ok(cloud::availability(conn)))?;
    let (backend, detail, endpoint_kind, cloud_reason) = match availability.config {
        Some(config) => {
            let detail = Some(config.detail());
            let kind = Some(config.endpoint_kind);
            (ProviderBackend::Cloud(config), detail, kind, String::new())
        }
        None => (
            ProviderBackend::Unavailable,
            None,
            None,
            availability.reason,
        ),
    };
    let available = matches!(&backend, ProviderBackend::Cloud(_));
    let streaming = matches!(
        &backend,
        ProviderBackend::Cloud(config) if cloud::supports_live_stream(&config.model)
    );
    let cloud_key = match &backend {
        ProviderBackend::Cloud(config) => cloud::provider_key(config),
        _ => "cloud".to_string(),
    };
    out.push(ResolvedProvider {
        key: cloud_key,
        status: VoiceProviderStatus {
            id: CLOUD_PROVIDER_ID.into(),
            kind: "cloud".into(),
            name: "云端语音".into(),
            detail,
            endpoint_kind,
            extension_id: None,
            available,
            streaming,
            reason: cloud_reason.clone(),
            active: false,
        },
        backend,
    });

    let global_reason = if out.iter().any(|provider| provider.status.available) {
        String::new()
    } else {
        match (local_reason.is_empty(), cloud_reason.is_empty()) {
            // 两边都说得出原因：整体提示比详情短，具体原因在详情里分开展示。
            (false, false) => format!("本地语音：{local_reason}；云端语音：{cloud_reason}"),
            (false, true) => local_reason,
            (true, false) => cloud_reason,
            (true, true) => "没有可用的语音提供方。".into(),
        }
    };

    Ok((out, global_reason))
}

/// 当前该用哪个提供方：用户显式选的可用就用它，否则取第一个可用的。
/// 语音输入（[`build_status`]）和深度AI 文件转写（[`active_service`]）只认这一处。
fn active_provider_id(
    providers: &[ResolvedProvider],
    preference: Option<&str>,
) -> Option<String> {
    preference
        .filter(|id| {
            providers
                .iter()
                .any(|provider| provider.status.available && provider.status.id == *id)
        })
        .map(str::to_string)
        .or_else(|| {
            providers
                .iter()
                .find(|provider| provider.status.available)
                .map(|provider| provider.status.id.clone())
        })
}

fn build_status(
    state: &AppState,
    session_id: Option<&str>,
    manager: &VoiceManager,
) -> Result<VoiceStatus> {
    let enabled = state.with_db(|conn| {
        Ok(db::get_meta(conn, META_ENABLED)?.as_deref() == Some("1"))
    })?;
    // 这里只存用户**显式选择**的提供方；自动回退不写，本地恢复后还能回到本地。
    let preference = state
        .with_db(|conn| db::get_meta(conn, META_ACTIVE_PROVIDER))?
        .filter(|id| !id.trim().is_empty());

    let (mut providers, global_reason) = collect_providers(state, session_id)?;
    let (phase, started, _recording_provider, last_error) = manager.phase();

    // 提供方选择与开关分开算：模型设置页在开关关着时也要显示当前会用哪一个。
    // 开关只决定话筒显不显示、能不能开始录音（见下面的 `available`）。
    let active = active_provider_id(&providers, preference.as_deref());
    for provider in &mut providers {
        provider.status.active = active.as_deref() == Some(provider.status.id.as_str());
    }

    let active_is_cloud = active
        .as_deref()
        .and_then(|id| providers.iter().find(|provider| provider.status.id == id))
        .map(|provider| provider.status.kind == "cloud")
        .unwrap_or(false);
    // 只有「用户没显式选云端、但本地不可用所以自动落到云端」才提示一次。
    let cloud_notice = if enabled
        && active_is_cloud
        && preference.as_deref() != Some(CLOUD_PROVIDER_ID)
        && manager.take_cloud_notice()
    {
        providers
            .iter()
            .find(|provider| provider.status.id == CLOUD_PROVIDER_ID)
            .map(|provider| {
                let target = provider.status.detail.as_deref().unwrap_or("云端语音");
                format!(
                    "本地语音不可用，已自动使用云端语音：录音会在停止后发送到「{target}」识别。"
                )
            })
    } else {
        None
    };

    let available = enabled && active.is_some();
    let reason = if !enabled {
        "语音输入已关闭。".to_string()
    } else if available {
        String::new()
    } else {
        global_reason
    };
    let recording_ms = started.map(|at| at.elapsed().as_millis() as u64);

    Ok(VoiceStatus {
        enabled,
        available,
        reason,
        active_provider_id: active,
        providers: providers
            .into_iter()
            .map(|provider| provider.status)
            .collect(),
        phase: phase.as_str().into(),
        recording_ms,
        max_recording_ms: MAX_RECORDING_MS,
        recording_id: manager.recording_id(),
        last_error,
        cloud_notice,
    })
}

fn emit_state(app: &AppHandle, state: &AppState, session_id: Option<&str>) {
    match build_status(state, session_id, &state.voice) {
        Ok(status) => {
            let _ = app.emit(VOICE_STATE_EVENT, status);
        }
        Err(error) => {
            eprintln!("Kivai 语音：生成状态失败：{error}");
        }
    }
}

/// 按 id 找提供方。**只看当前可用的**；找不到说明它刚刚不可用了。
fn resolve_by_id(
    state: &AppState,
    session_id: Option<&str>,
    id: &str,
) -> Result<Option<ResolvedProvider>> {
    let (providers, _) = collect_providers(state, session_id)?;
    Ok(providers
        .into_iter()
        .find(|provider| provider.status.id == id && provider.status.available))
}

/// 实时预览线程：每隔 [`PREVIEW_INTERVAL`] 把已经录到的声音整段重识别一次，
/// 把结果当临时文字发给界面。
///
/// 不做流式模型那种逐块拼接：SenseVoice 不是流式模型，切块会在句子中间断开，
/// 接缝处的字更容易错。整段重识别结果连贯，代价是越到后面推理越慢——30 秒
/// 封顶，且一轮没跑完就不会开下一轮，最多是预览间隔变长，不会堆积。
fn spawn_preview(
    app: AppHandle,
    key: String,
    spec: VoiceSpec,
    root: PathBuf,
    recording_id: u64,
    stop: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kivai-voice-preview".into())
        .spawn(move || {
            use tauri::Manager;
            loop {
                std::thread::sleep(PREVIEW_INTERVAL);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // 每轮重新从 AppHandle 取状态；线程不长期借用 AppState。
                let state = app.state::<AppState>();
                let (phase, started, _, _) = state.voice.phase();
                if phase != Phase::Recording {
                    break;
                }
                let Some((samples, rate, id)) = state.voice.snapshot_audio() else {
                    continue;
                };
                // 序号对不上 = 上一轮录音的残余线程，别再碰这一轮。
                if id != recording_id {
                    break;
                }
                if rate == 0 || samples.len() * 1000 < rate as usize * PREVIEW_MIN_MS {
                    continue;
                }
                let mut pcm = audio::to_target_rate(&samples, rate);
                // 这一轮的原采样只在重采样时用一下，别带进推理。
                drop(samples);
                let cap = audio::TARGET_RATE as usize * audio::MAX_SECONDS as usize;
                if pcm.len() > cap {
                    pcm.truncate(cap);
                }

                let text = match state
                    .voice
                    .transcribe(&key, &spec, &root, &pcm)
                    .map(|result| result.text)
                {
                    Ok(text) => text,
                    Err(error) => {
                        // 预览失败不打扰用户：正式识别还会再试一次并给出原因。
                        eprintln!("Kivai 语音：预览识别失败：{error}");
                        continue;
                    }
                };
                let text = text.trim().to_string();
                // 还没听出字：保留上一次的临时文字，别让输入框忽隐忽现。
                if text.is_empty() {
                    continue;
                }

                // 推理可能跨过「用户点了停止」这一步，发之前再核一次：
                // 序号和阶段都对，这条临时结果才属于眼下这一轮。
                let (phase, _, _, _) = state.voice.phase();
                if stop.load(Ordering::Relaxed)
                    || phase != Phase::Recording
                    || state.voice.recording_id() != recording_id
                {
                    break;
                }
                let recording_ms = started
                    .map(|at| at.elapsed().as_millis() as u64)
                    .unwrap_or_default();
                let _ = app.emit(
                    VOICE_PARTIAL_EVENT,
                    VoicePartial {
                        text,
                        recording_id,
                        recording_ms,
                    },
                );
            }
        })
        .map_err(|error| eprintln!("Kivai 语音：启动实时预览线程失败：{error}"))
        .ok()
}

// ─────────────────────────── 命令 ───────────────────────────

#[tauri::command]
pub async fn voice_status(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<VoiceStatus> {
    build_status(&state, session_id.as_deref(), &state.voice)
}

/// 「刷新一下」：重新扫一遍插件，返回最新状态。
///
/// 顺手丢掉已载入的推理会话：刷新最常见的原因就是「我把模型文件放进去了」，
/// 而缓存键只看扩展 id + 清单哈希，看不到文件被替换。
#[tauri::command]
pub async fn voice_rescan(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<VoiceStatus> {
    state.voice.clear_engine();
    build_status(&state, session_id.as_deref(), &state.voice)
}

#[tauri::command]
pub async fn voice_select_provider(
    state: State<'_, AppState>,
    session_id: Option<String>,
    provider_id: Option<String>,
) -> Result<VoiceStatus> {
    let preference = provider_id.filter(|id| !id.trim().is_empty());
    if let Some(id) = &preference {
        let (providers, _) = collect_providers(&state, session_id.as_deref())?;
        if !providers
            .iter()
            .any(|provider| provider.status.available && &provider.status.id == id)
        {
            return Err(KivaiError::Msg("这个语音提供方当前不可用。".into()));
        }
    }
    // 只记用户的**显式选择**。传 `None` = 恢复「自动挑一个」，不是「没有提供方」。
    state.with_db(|conn| {
        db::set_meta(
            conn,
            META_ACTIVE_PROVIDER,
            preference.as_deref().unwrap_or(""),
        )
    })?;
    build_status(&state, session_id.as_deref(), &state.voice)
}

/// 主开关。关掉时顺手取消正在进行的录音：话筒已经藏起来，再让采集跑着
/// 只会让人以为程序还在偷听。
#[tauri::command]
pub async fn voice_set_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    enabled: bool,
) -> Result<VoiceStatus> {
    if !enabled {
        // 只掐正在进行的采集。识别已经发出去（本地推理 / 云端请求）就让它跑完：
        // 半路把阶段改成 idle，会让下一次「开始录音」和这次识别撞在一起。
        let (phase, _, _, _) = state.voice.phase();
        if phase == Phase::Recording {
            state.voice.cancel();
        }
    }
    state.with_db(|conn| {
        db::set_meta(conn, META_ENABLED, if enabled { "1" } else { "0" })
    })?;
    let status = build_status(&state, session_id.as_deref(), &state.voice)?;
    let _ = app.emit(VOICE_STATE_EVENT, status.clone());
    Ok(status)
}

#[tauri::command]
pub async fn voice_start(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<VoiceStatus> {
    let status = build_status(&state, session_id.as_deref(), &state.voice)?;
    if !status.available {
        return Err(KivaiError::Msg(if status.reason.is_empty() {
            "没有可用的语音提供方。".into()
        } else {
            status.reason.clone()
        }));
    }
    // 这一轮就用状态里定下的那个；录音中途在设置里换提供方也不影响这一段。
    let Some(provider_id) = status.active_provider_id.clone() else {
        return Err(KivaiError::Msg("还没有可用的语音提供方。".into()));
    };
    // 状态刚算过，但插件可能在这一瞬间被关掉；开始前再核一次。
    let Some(provider) = resolve_by_id(&state, session_id.as_deref(), &provider_id)? else {
        return Err(KivaiError::Msg(match provider_id.as_str() {
            CLOUD_PROVIDER_ID => "云端语音刚刚不可用了，请刷新后再试。".into(),
            _ => "语音插件刚刚不可用了，请刷新后再试。".into(),
        }));
    };
    state.voice.begin(provider_id)?;
    // 采集已经在跑，按提供方起「边说边识别」：
    // - 本地插件：进程内整段重识别；
    // - 云端实时模型：WebSocket 边传边出字；
    // - 云端文件式模型：没有预览，停止后整段上传一次。
    match realtime_config(&provider) {
        Some(config) => {
            let recording_id = state.voice.recording_id();
            if let Err(message) =
                state.voice.start_stream(app.clone(), &config, recording_id)
            {
                // 连不上就别让用户对着一只没反应的录音界面说话。
                state.voice.cancel();
                let status =
                    build_status(&state, session_id.as_deref(), &state.voice)?;
                let _ = app.emit(VOICE_STATE_EVENT, status);
                return Err(KivaiError::Msg(message));
            }
        }
        None => state.voice.start_preview(app.clone(), provider),
    }
    let status = build_status(&state, session_id.as_deref(), &state.voice)?;
    let _ = app.emit(VOICE_STATE_EVENT, status.clone());
    Ok(status)
}

#[tauri::command]
pub async fn voice_stop(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<VoiceTranscript> {
    // 先取这一轮的提供方，再收尾；`finish` 会把它清掉。
    let Some(provider_id) = state.voice.recording_provider() else {
        return Err(KivaiError::Msg("现在没有在录音。".into()));
    };
    let capture = state.voice.take_capture()?;
    emit_state(&app, &state, session_id.as_deref());

    let sample_rate = capture.sample_rate;
    let (samples, truncated) = capture.finish();
    if samples.is_empty() {
        let message = "没有录到声音，检查一下麦克风再试。".to_string();
        state.voice.finish(Some(message.clone()));
        emit_state(&app, &state, session_id.as_deref());
        return Err(KivaiError::Msg(message));
    }

    let Some(provider) = resolve_by_id(&state, session_id.as_deref(), &provider_id)? else {
        let message = "语音提供方刚刚不可用了，这一段没有识别。".to_string();
        state.voice.finish(Some(message.clone()));
        emit_state(&app, &state, session_id.as_deref());
        return Err(KivaiError::Msg(message));
    };

    let started = Instant::now();
    // 本地在进程内推理；云端文件式模型把整段 WAV 发一次；云端实时模型在
    // 录音期间已经边走边传完了，这里只是等它收尾给最终文字。
    let result = match &provider.backend {
        ProviderBackend::Local { spec, root } => {
            let pcm = prepare_pcm(samples, sample_rate);
            state
                .voice
                .transcribe(&provider.key, spec, root, &pcm)
                .map(|result| result.text)
        }
        ProviderBackend::Cloud(config) if cloud::supports_live_stream(&config.model) => {
            match state.voice.take_stream() {
                Some(session) => session.wait(Duration::from_secs(30)),
                None => Err("实时语音会话丢失了，请重新说一遍。".to_string()),
            }
        }
        ProviderBackend::Cloud(config) => {
            let pcm = prepare_pcm(samples, sample_rate);
            cloud::transcribe(config, &pcm).await
        }
        ProviderBackend::Unavailable => Err("语音提供方当前不可用。".to_string()),
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match result {
        Ok(text) => {
            state.voice.finish(None);
            let transcript = VoiceTranscript {
                text: text.trim().to_string(),
                provider_id: provider.status.id.clone(),
                elapsed_ms,
                truncated,
            };
            let _ = app.emit(VOICE_TRANSCRIPT_EVENT, transcript.clone());
            emit_state(&app, &state, session_id.as_deref());
            Ok(transcript)
        }
        Err(message) => {
            eprintln!("Kivai 语音：识别失败：{message}");
            state.voice.finish(Some(message.clone()));
            emit_state(&app, &state, session_id.as_deref());
            Err(KivaiError::Msg(message))
        }
    }
}

/// 放弃这一段录音，不识别、不出文字。
#[tauri::command]
pub async fn voice_cancel(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<VoiceStatus> {
    state.voice.cancel();
    let status = build_status(&state, session_id.as_deref(), &state.voice)?;
    let _ = app.emit(VOICE_STATE_EVENT, status.clone());
    Ok(status)
}

/// AI模型页「语音模型」卡片上的「测试」按钮。
///
/// 拿一段内置的短人声（「你好，语音测试。」）走一遍**真实的**云端识别链路，
/// 验证「接入点 + 模型 + 协议」配得对，还能顺便看到识别结果。之前用 1 秒纯静音，
/// Qwen Token Plan 的 qwen-audio-asr 会把它当无效音频直接回 400（有时只有 `{}`），
/// 配置正确也测不过。发出去的是程序内置的测试语音，不是用户的录音，但请求会带着
/// 接入点存的 Key 发到真实服务商——所以这个命令只在用户主动点按钮时调用，不会自动跑。
#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct VoiceCloudTest {
    pub elapsed_ms: u64,
    /// 服务商返回的文本。
    pub text: String,
}

#[tauri::command]
pub async fn voice_test_cloud(state: State<'_, AppState>) -> Result<VoiceCloudTest> {
    let availability = state.with_db(|conn| Ok(cloud::availability(conn)))?;
    let Some(config) = availability.config else {
        return Err(KivaiError::Msg(availability.reason));
    };
    let started = Instant::now();
    // 实时模型没有批量接口，用同样的内置短语音走一次 WebSocket 握手 + 收尾，
    // 验的是地址、Key、模型和协议，不是识别质量。
    let text = if cloud::supports_live_stream(&config.model) {
        realtime::probe(&config).await.map_err(KivaiError::Msg)?;
        String::new()
    } else {
        let pcm = cloud::test_pcm();
        cloud::transcribe(&config, &pcm)
            .await
            .map_err(KivaiError::Msg)?
    };
    Ok(VoiceCloudTest {
        elapsed_ms: started.elapsed().as_millis() as u64,
        text: text.trim().to_string(),
    })
}

/// 给深度AI 的 `kivai_transcribe_audio` 挑后端：和语音输入同一套提供方选择
/// （显式选择 > 第一个可用；本地插件在前、云端兜底），但**不看
/// `voice_enabled` 主开关**——那个开关只管话筒和界面，模型读音频文件是另一回事。
///
/// 没有可用提供方就返回 `None`，工具也就不出现在清单里。
pub fn active_service(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<Option<Arc<dyn file_transcribe::AudioFileTranscriber>>> {
    let preference = state
        .with_db(|conn| db::get_meta(conn, META_ACTIVE_PROVIDER))?
        .filter(|id| !id.trim().is_empty());
    let (providers, _) = collect_providers(state, session_id)?;
    let Some(active) = active_provider_id(&providers, preference.as_deref()) else {
        return Ok(None);
    };
    let Some(provider) = providers
        .into_iter()
        .find(|provider| provider.status.id == active)
    else {
        return Ok(None);
    };
    Ok(Some(match provider.backend {
        ProviderBackend::Local { spec, root } => {
            Arc::new(file_transcribe::LocalTranscriber {
                manager: state.voice.clone(),
                key: provider.key,
                spec,
                root,
                name: provider.status.name,
            }) as Arc<dyn file_transcribe::AudioFileTranscriber>
        }
        ProviderBackend::Cloud(config) => {
            Arc::new(file_transcribe::CloudTranscriber { config })
                as Arc<dyn file_transcribe::AudioFileTranscriber>
        }
        ProviderBackend::Unavailable => return Ok(None),
    }))
}
