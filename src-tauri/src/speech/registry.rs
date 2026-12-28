//! 提供方目录收集、本地引擎缓存与统一执行入口 [`SpeechHub`]。
//!
//! 一轮对话开始时构建一次 [`SpeechHub`] 快照塞进 `MediaRuntime`，这一轮内
//! 提供方列表和配置保持稳定；设置页的命令则每次现查。
//! 本地引擎按 `(扩展 id, 清单哈希)` 缓存，**最多常驻一个已载入引擎**；模型在
//! 第一次合成时才载入，切换提供方或刷新时释放旧引擎。

use super::config::{CurrentVoice, SpeechConfig, CLOUD_PROVIDER_ID};
use super::engine::{LocalTtsEngine, SynthAudio, SynthRequest};
use super::provider::{
    self, HubProvider, ResolvedView, ResolvedVoice, SpeechBackend, SpeechProviderStatus,
    TtsVoiceInfo,
};
use crate::deep::extension::capability;
use crate::deep::extension::discovery::ExtensionPackage;
use crate::deep::extension::manifest::{Capability, TtsSpec};
use crate::error::{KivaiError, Result};
use crate::media::settings::{self, SpeechProfile};
use crate::media::speech::{self, SpeechRequest};
use crate::state::AppState;
use crate::tools::ToolFailure;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// 空闲卸载定时任务的检查间隔。
const REAPER_TICK: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct SpeechManager {
    inner: Mutex<ManagerInner>,
}

#[derive(Default)]
struct ManagerInner {
    cache: Option<CachedLocal>,
    /// 是否已经有一个空闲卸载定时任务在跑（单例）。
    reaper_running: bool,
}

struct CachedLocal {
    key: String,
    engine: Arc<dyn LocalTtsEngine>,
    idle_ttl: Option<Duration>,
    use_state: Arc<EngineUseState>,
}

/// 一个已载入引擎的使用状态：在途合成数 + 最后一次使用时间。
struct EngineUseState {
    in_flight: AtomicUsize,
    last_used: Mutex<Instant>,
}

impl EngineUseState {
    fn new() -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            last_used: Mutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        if let Ok(mut last) = self.last_used.lock() {
            *last = Instant::now();
        }
    }
}

/// 一次合成的在途计数；`Drop` 时归还并刷新最后使用时间。
struct UseGuard {
    state: Arc<EngineUseState>,
}

impl Drop for UseGuard {
    fn drop(&mut self) {
        self.state.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.state.touch();
    }
}

impl SpeechManager {
    fn engine_for(
        self: &Arc<Self>,
        key: &str,
        spec: &TtsSpec,
        root: &PathBuf,
    ) -> Result<(Arc<dyn LocalTtsEngine>, UseGuard)> {
        let mut inner = self.inner.lock().map_err(|_| {
            KivaiError::Msg("配音引擎的内部锁坏了，重启 Kivai 后再试。".into())
        })?;
        if let Some(cached) = inner.cache.as_ref() {
            if cached.key == key {
                cached.use_state.touch();
                cached.use_state.in_flight.fetch_add(1, Ordering::AcqRel);
                return Ok((
                    cached.engine.clone(),
                    UseGuard {
                        state: cached.use_state.clone(),
                    },
                ));
            }
        }
        let engine: Arc<dyn LocalTtsEngine> = match spec {
            TtsSpec::Matcha(m) => {
                Arc::new(super::matcha::MatchaEngine::new(m.as_ref().clone(), root.clone()))
            }
            TtsSpec::MossNano(t) => {
                Arc::new(super::moss::MossEngine::new(t.as_ref().clone(), root.clone()))
            }
        };
        let use_state = Arc::new(EngineUseState::new());
        use_state.in_flight.fetch_add(1, Ordering::AcqRel);
        let idle_ttl = engine.idle_ttl();
        let old = inner.cache.replace(CachedLocal {
            key: key.to_string(),
            engine: engine.clone(),
            idle_ttl,
            use_state: use_state.clone(),
        });
        let mut reaper_handle = None;
        if idle_ttl.is_some() && !inner.reaper_running {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                inner.reaper_running = true;
                reaper_handle = Some(handle);
            }
        }
        drop(inner);
        // 旧引擎必须在锁外释放（ORT session 的析构不便宜）。
        drop(old);
        if let Some(handle) = reaper_handle {
            let weak = Arc::downgrade(self);
            handle.spawn(async move {
                loop {
                    tokio::time::sleep(REAPER_TICK).await;
                    let Some(manager) = weak.upgrade() else {
                        return;
                    };
                    if !manager.reap_once() {
                        return;
                    }
                }
            });
        }
        Ok((
            engine,
            UseGuard {
                state: use_state,
            },
        ))
    }

    /// 检查一次空闲卸载。返回 `true` 表示还需继续定时检查。
    fn reap_once(&self) -> bool {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                return false;
            }
        };
        let Some(cached) = inner.cache.as_ref() else {
            inner.reaper_running = false;
            return false;
        };
        let Some(ttl) = cached.idle_ttl else {
            inner.reaper_running = false;
            return false;
        };
        let in_flight = cached.use_state.in_flight.load(Ordering::Acquire);
        let idle = cached
            .use_state
            .last_used
            .lock()
            .map(|last| last.elapsed() >= ttl)
            .unwrap_or(false);
        if in_flight == 0 && idle {
            let old = inner.cache.take();
            inner.reaper_running = false;
            drop(inner);
            drop(old);
            false
        } else {
            true
        }
    }

    pub fn clear_engine(&self) {
        let old = self
            .inner
            .lock()
            .ok()
            .and_then(|mut inner| inner.cache.take());
        // 在锁外释放。
        drop(old);
    }
}

fn local_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1)))
}

/// 收集云端和本地提供方（顺序：云端在前，本地按扩展顺序）。
pub fn collect_providers(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<(Vec<HubProvider>, String)> {
    let mut out = Vec::new();
    let (cloud, cloud_reason) = collect_cloud(state)?;
    out.push(cloud);

    let (mut locals, local_reason) = collect_local(state, session_id)?;
    out.append(&mut locals);

    let reason = if out.iter().any(|p| p.status.available) {
        String::new()
    } else {
        match (cloud_reason.is_empty(), local_reason.is_empty()) {
            (false, false) => {
                format!("云端配音：{cloud_reason}；本地配音：{local_reason}")
            }
            (false, true) => cloud_reason,
            (true, false) => local_reason,
            (true, true) => "没有可用的配音提供方。".into(),
        }
    };
    Ok((out, reason))
}

fn collect_cloud(state: &AppState) -> Result<(HubProvider, String)> {
    let detailed = state.with_db(|conn| Ok(settings::speech_profile_detailed(conn)))?;
    Ok(cloud_provider(detailed))
}

/// 把云端配音配置解析结果变成一个提供方条目。子 Agent 的运行时没有完整
/// `AppState`，也直接复用这里。
pub fn cloud_provider(
    detailed: std::result::Result<SpeechProfile, settings::ResolveError>,
) -> (HubProvider, String) {
    match detailed {
        Ok(profile) => {
            let detail = format!(
                "{} · {}",
                profile.media.endpoint_label, profile.media.model
            );
            let supports_speed = super::cloud::supports_speed(&profile);
            let status = SpeechProviderStatus {
                id: CLOUD_PROVIDER_ID.into(),
                kind: "cloud".into(),
                name: "云端配音".into(),
                detail: Some(detail),
                endpoint_kind: Some(profile.media.endpoint_kind),
                extension_id: None,
                available: true,
                reason: String::new(),
                active: false,
                voices: Vec::new(),
                voice_clone: false,
                supports_speed,
                max_chars: super::cloud::max_chars_for(&profile),
                output_format: if supports_speed {
                    "MP3 / WAV".into()
                } else {
                    "WAV".into()
                },
            };
            (
                HubProvider {
                    status,
                    backend: SpeechBackend::Cloud(profile),
                },
                String::new(),
            )
        }
        Err(err) => {
            let reason = format!("云端配音不可用：{}", err.reason());
            (
                HubProvider {
                    status: SpeechProviderStatus {
                        id: CLOUD_PROVIDER_ID.into(),
                        kind: "cloud".into(),
                        name: "云端配音".into(),
                        detail: None,
                        endpoint_kind: None,
                        extension_id: None,
                        available: false,
                        reason: reason.clone(),
                        active: false,
                        voices: Vec::new(),
                        voice_clone: false,
                        supports_speed: false,
                        max_chars: speech::MAX_SPEECH_CHARS,
                        output_format: "MP3 / WAV".into(),
                    },
                    backend: SpeechBackend::Unavailable,
                },
                reason,
            )
        }
    }
}

fn collect_local(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<(Vec<HubProvider>, String)> {
    let deep_on = state.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
    if !deep_on {
        return Ok((
            Vec::new(),
            "深度AI 已关闭：打开深度AI 后本地配音插件才会加载。".into(),
        ));
    }
    let ctx = crate::deep::extension::host::access_and_packages(state, session_id)?;
    let grants = state.with_db(|conn| capability::grants_for(conn, &ctx.packages))?;
    Ok(collect_local_packages(
        &ctx.packages,
        &ctx.enabled_plugins,
        &grants,
    ))
}

/// 从已加载的扩展包里挑出带 `tts` 块的插件。插件没添加时根本不在 `packages`
/// 里；已添加但未开启的插件仍会列出（「其他」和提供方列表照常展示，带「未开启」
/// 原因），只是当前配音下拉框里不展示它的角色和音色。`voice.output` 授权和
/// 文件存在性逐一检查；子 Agent 用自己那份扩展加载结果调用这里。
pub fn collect_local_packages(
    packages: &[Arc<ExtensionPackage>],
    enabled_plugins: &HashSet<String>,
    grants: &HashMap<String, HashSet<Capability>>,
) -> (Vec<HubProvider>, String) {
    let mut out = Vec::new();
    for package in packages {
        let Some(spec) = package.manifest.tts.clone() else {
            continue;
        };
        let enabled = enabled_plugins.contains(package.id());
        let granted = grants
            .get(package.id())
            .map(|set| set.contains(&Capability::VoiceOutput))
            .unwrap_or(false);
        let files = spec.required_files();
        let (available, reason) = if !enabled {
            (false, "插件未开启".to_string())
        } else if !granted {
            (false, "还没有授权「配音」".to_string())
        } else if let Some((label, path)) = files
            .iter()
            .find(|(_, path)| !package.root.join(*path).is_file())
        {
            let missing = package.root.join(*path);
            let reason = match spec.moss_variant() {
                Some(variant) => format!(
                    "{label}文件不存在：{}（当前变体：{variant}）",
                    missing.display()
                ),
                None => format!("{label}文件不存在：{}", missing.display()),
            };
            (false, reason)
        } else {
            (true, String::new())
        };

        out.push(HubProvider {
            status: SpeechProviderStatus {
                id: package.id().to_string(),
                kind: "localPlugin".into(),
                name: package.manifest.name.clone(),
                detail: None,
                endpoint_kind: None,
                extension_id: Some(package.id().to_string()),
                available,
                reason,
                active: false,
                voices: super::voice_store::merged(&spec, &package.root)
                    .into_iter()
                    .map(|(v, cloned)| TtsVoiceInfo {
                        id: v.id,
                        label: v.label,
                        default: v.default,
                        cloned,
                    })
                    .collect(),
                voice_clone: super::voice_store::clone_supported(&spec),
                supports_speed: spec.supports_speed(),
                max_chars: speech::MAX_SPEECH_CHARS,
                output_format: "WAV".into(),
            },
            backend: SpeechBackend::Local {
                key: format!("{}-{}", package.id(), package.manifest_hash),
                spec,
                root: package.root.clone(),
            },
        });
    }

    let reason = if out.is_empty() {
        "还没有本地配音插件。到扩展面板安装一个提供配音能力的插件并授权、开启后就能用了。"
            .into()
    } else if out.iter().all(|p| !p.status.available) {
        out.iter()
            .find(|p| !p.status.reason.is_empty())
            .map(|p| p.status.reason.clone())
            .unwrap_or_else(|| "本地配音插件还没准备好。".into())
    } else {
        String::new()
    };
    (out, reason)
}

/// 一轮对话里固定下来的配音能力快照。
pub struct SpeechHub {
    http: reqwest::Client,
    manager: Arc<SpeechManager>,
    providers: Vec<HubProvider>,
    config: SpeechConfig,
    active_id: Option<String>,
    active_warnings: Vec<String>,
}

impl SpeechHub {
    pub fn resolve_current(&self) -> std::result::Result<ResolvedVoice, String> {
        provider::resolve_current(
            &self.providers,
            self.active_id.as_deref(),
            &self.active_warnings,
            &self.config,
        )
    }

    pub fn resolve_selection(
        &self,
        provider: Option<&str>,
        role: Option<&str>,
        voice: Option<&str>,
    ) -> std::result::Result<ResolvedVoice, String> {
        provider::resolve_selection(
            &self.providers,
            self.active_id.as_deref(),
            &self.active_warnings,
            &self.config,
            provider,
            role,
            voice,
        )
    }

    /// 按提供方分组的角色/音色清单，附在「音色不被接受」的报错后面。
    pub fn catalog_hint(&self) -> String {
        provider::catalog_hint(&self.providers, &self.config, None)
    }

    /// 唯一执行入口。`request.voice` 会被 target 的解析结果覆盖，调用方只需
    /// 关心文本、格式和语速。
    pub async fn synthesize(
        &self,
        target: &ResolvedVoice,
        request: SynthRequest,
        cancel: &CancellationToken,
    ) -> std::result::Result<SynthAudio, ToolFailure> {
        let provider = provider::find_provider(&self.providers, &target.provider_id)
            .ok_or_else(|| {
                ToolFailure::failed(format!(
                    "配音提供方「{}」在这一次对话开始后已经不可用了，请重新发送一次。",
                    target.provider_name
                ))
            })?;
        match &provider.backend {
            SpeechBackend::Cloud(profile) => {
                let req = SpeechRequest {
                    text: request.text,
                    voice: target.voice.clone(),
                    format: request.format,
                    speed: request.speed,
                };
                super::cloud::synthesize(&self.http, profile, &req, cancel).await
            }
            SpeechBackend::Local { key, spec, root } => {
                let mut req = request;
                req.voice = target.voice.clone();
                run_local(
                    self.manager.clone(),
                    key.clone(),
                    spec.clone(),
                    root.clone(),
                    req,
                    cancel,
                )
                .await
            }
            SpeechBackend::Unavailable => Err(ToolFailure::failed(format!(
                "配音提供方「{}」当前不可用：{}",
                target.provider_name, provider.status.reason
            ))),
        }
    }
}

async fn run_local(
    manager: Arc<SpeechManager>,
    key: String,
    spec: TtsSpec,
    root: PathBuf,
    req: SynthRequest,
    cancel: &CancellationToken,
) -> std::result::Result<SynthAudio, ToolFailure> {
    // 进程级并发 1：同一时刻只跑一个本地模型。等待期间也能取消。
    let permit = tokio::select! {
        _ = cancel.cancelled() => return Err(ToolFailure::failed("已取消。")),
        permit = local_semaphore().clone().acquire_owned() => permit.map_err(|_| {
            ToolFailure::failed("本地配音队列不可用，请重启 Kivai 后再试。")
        })?,
    };
    let (engine, guard) = manager
        .engine_for(&key, &spec, &root)
        .map_err(|e| ToolFailure::failed(format!("本地配音失败：{e}")))?;
    if req.speed.is_some() && !engine.supports_speed() {
        return Err(ToolFailure::failed(format!(
            "本地配音失败：「{}」不支持语速。",
            spec.engine()
        )));
    }
    let timeout = engine.timeout();
    let timeout_secs = timeout.as_secs();
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = engine.synthesize(&req);
        drop(guard);
        result
    });
    tokio::select! {
        _ = cancel.cancelled() => Err(ToolFailure::failed("已取消。")),
        joined = tokio::time::timeout(timeout, handle) => match joined {
            Ok(Ok(Ok(audio))) => Ok(audio),
            Ok(Ok(Err(e))) => Err(ToolFailure::failed(format!("本地配音失败：{e}"))),
            Ok(Err(join_err)) => Err(ToolFailure::failed(format!(
                "本地配音的线程异常结束（{join_err}），这次没有生成音频。"
            ))),
            Err(_) => Err(ToolFailure::failed(format!(
                "本地配音超过 {timeout_secs} 秒还没回来，已放弃。"
            ))),
        },
    }
}

/// 用已收集好的提供方和配置组装一轮对话的快照；没有任何可用提供方时返回
/// `None`，配音工具不出现。
pub fn hub_from_providers(
    http: reqwest::Client,
    manager: Arc<SpeechManager>,
    mut providers: Vec<HubProvider>,
    config: SpeechConfig,
) -> Option<Arc<SpeechHub>> {
    let (active_id, active_warnings) =
        provider::select_active(&providers, config.provider.as_deref());
    let any_available = providers.iter().any(|p| p.status.available);
    for p in &mut providers {
        p.status.active = active_id.as_deref() == Some(p.status.id.as_str());
    }
    if !any_available {
        return None;
    }
    Some(Arc::new(SpeechHub {
        http,
        manager,
        providers,
        config,
        active_id,
        active_warnings,
    }))
}

/// 构建一轮对话用的快照。没有任何可用提供方时返回 `None`，配音工具不出现。
pub fn build_hub(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<Option<Arc<SpeechHub>>> {
    let (providers, _reason) = collect_providers(state, session_id)?;
    let config = state.with_db(|conn| super::config::load(conn))?;
    Ok(hub_from_providers(
        state.http.clone(),
        state.speech.clone(),
        providers,
        config,
    ))
}

/// 设置页拿到的完整配音状态。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechStateView {
    pub available: bool,
    /// 没有可用提供方时的整体说明。
    pub reason: String,
    /// 用户显式选的提供方偏好（`null` = 自动）。
    pub provider: Option<String>,
    pub active_provider_id: Option<String>,
    pub providers: Vec<SpeechProviderStatus>,
    pub current: super::config::CurrentVoice,
    pub saved: Vec<SavedVoiceView>,
    pub resolved: ResolvedView,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedVoiceView {
    pub id: String,
    pub provider: String,
    /// 提供方显示名；提供方不存在时就是 id。
    pub provider_name: String,
    pub label: String,
    pub voice: String,
    pub available: bool,
    pub reason: String,
}

pub fn build_state(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<SpeechStateView> {
    let (mut providers, reason) = collect_providers(state, session_id)?;
    let config = state.with_db(|conn| super::config::load(conn))?;
    let (active_id, active_warnings) =
        provider::select_active(&providers, config.provider.as_deref());
    let resolved = provider::resolve_current(
        &providers,
        active_id.as_deref(),
        &active_warnings,
        &config,
    );
    // 「使用中」跟着当前音色解析到的提供方走；解析失败时固定条目仍认所属
    // 提供方的 id，其余情况回退到提供方偏好。
    let shown_active_id = match &resolved {
        Ok(r) => Some(r.provider_id.clone()),
        Err(_) => match &config.current {
            CurrentVoice::Saved { entry_id } => config
                .saved
                .iter()
                .find(|e| e.id == *entry_id)
                .map(|e| e.provider.clone())
                .or_else(|| active_id.clone()),
            CurrentVoice::Auto { .. } => active_id.clone(),
        },
    };
    for p in &mut providers {
        p.status.active = shown_active_id.as_deref() == Some(p.status.id.as_str());
    }
    let resolved_view = ResolvedView::from_result(&resolved);
    let available = providers.iter().any(|p| p.status.available);
    // 角色条目全部返回：所属提供方在当前目录里找不到的（本地插件还没添加或
    // 已被移除）由设置页放进「其他 → 失效角色」卡片；插件已添加但未开启的
    // 仍按正常提供方分组展示。配置里的条目本身不动，重新添加插件后会恢复。
    let saved = config
        .saved
        .iter()
        .map(|entry| {
            let provider = providers.iter().find(|p| p.status.id == entry.provider);
            let (provider_name, available, reason) = match provider {
                Some(p) if p.status.available => (p.status.name.clone(), true, String::new()),
                Some(p) => (
                    p.status.name.clone(),
                    false,
                    if p.status.reason.trim().is_empty() {
                        "该提供方当前不可用".into()
                    } else {
                        p.status.reason.clone()
                    },
                ),
                None => (
                    entry.provider.clone(),
                    false,
                    "所属插件还没添加或已被移除".into(),
                ),
            };
            SavedVoiceView {
                id: entry.id.clone(),
                provider: entry.provider.clone(),
                provider_name,
                label: entry.label.clone(),
                voice: entry.voice.clone(),
                available,
                reason,
            }
        })
        .collect();
    Ok(SpeechStateView {
        available,
        reason,
        provider: config.provider,
        active_provider_id: active_id,
        providers: providers.iter().map(|p| p.status.clone()).collect(),
        current: config.current,
        saved,
        resolved: resolved_view,
    })
}

/// 试听/预览结果。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechPreview {
    pub elapsed_ms: u64,
    pub mime: String,
    pub bytes: u64,
    pub voice: String,
    pub voice_label: Option<String>,
    pub role: Option<String>,
    pub provider_id: String,
    pub provider_name: String,
    pub provider_kind: String,
    pub target: String,
    pub source_label: String,
    pub format: String,
    pub warnings: Vec<String>,
    pub audio_data_url: String,
}

/// 给试听用的固定句和上限。
/// 句中的称呼默认是「Kivai」，当前音色绑定了「其他」里的角色条目时换成角色名
/// （对话模型分配配音任务时用的也是这个角色名）。
pub const PREVIEW_TEXT: &str = "你好，我是Kivai。这是一段配音测试。";
pub const PREVIEW_TIMEOUT_SECS: u64 = 120;
pub const PREVIEW_MAX_BYTES: u64 = 4 * 1024 * 1024;

pub fn preview_text(role: Option<&str>) -> String {
    match role.map(str::trim).filter(|r| !r.is_empty()) {
        // 角色名直接接在「我是」后面：本地 Matcha 会把半角空格当成音素表中
        // 的 " " token 送进声学模型，角色名前会多出一声。
        Some(role) => format!("你好，我是{role}。这是一段配音测试。"),
        None => PREVIEW_TEXT.to_string(),
    }
}

/// 用当前音色走一遍和正式生成相同的解析 + 合成路径。不落盘、不写产物。
pub async fn preview_current(state: &AppState, session_id: Option<&str>) -> Result<SpeechPreview> {
    let hub = build_hub(state, session_id)?.ok_or_else(|| {
        let view = build_state(state, session_id).ok();
        let reason = view
            .map(|v| v.reason)
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| {
                "配音当前不可用：到「设置 → AI模型 → 配音」里配置云端模型或安装本地配音插件。"
                    .into()
            });
        KivaiError::Msg(reason)
    })?;
    let target = hub.resolve_current().map_err(KivaiError::Msg)?;
    // 试听不落盘，也不需要「已按 WAV 保存」这类正式生成才有的格式说明。
    let (format, _) = target.resolve_format(speech::SpeechFormat::Mp3);
    let warnings = target.warnings_with(None);
    let request = SynthRequest {
        text: preview_text(target.role.as_deref()),
        voice: target.voice.clone(),
        speed: None,
        format,
    };
    let timeout_secs = hub
        .providers
        .iter()
        .find(|p| p.status.id == target.provider_id)
        .and_then(|p| match &p.backend {
            SpeechBackend::Local { spec, .. } => Some(spec.timeout_secs()),
            _ => None,
        })
        .unwrap_or(PREVIEW_TIMEOUT_SECS);
    let cancel = CancellationToken::new();
    let started = std::time::Instant::now();
    let audio = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        hub.synthesize(&target, request, &cancel),
    )
    .await
    .map_err(|_| {
        KivaiError::Msg(format!(
            "试听超过 {timeout_secs} 秒没有回应，已放弃。"
        ))
    })?
    .map_err(|e| KivaiError::Msg(e.message().to_string()))?;

    if audio.bytes.len() as u64 > PREVIEW_MAX_BYTES {
        return Err(KivaiError::Msg(format!(
            "试听音频有 {}，超过 {} 的返回上限。配置看起来是通的，直接用对话生成即可。",
            crate::tools::human_size(audio.bytes.len() as u64),
            crate::tools::human_size(PREVIEW_MAX_BYTES)
        )));
    }
    use base64::Engine as _;
    let audio_data_url = format!(
        "data:{};base64,{}",
        audio.mime,
        base64::engine::general_purpose::STANDARD.encode(&audio.bytes)
    );
    let mut all_warnings = warnings;
    for w in audio.warnings {
        if !all_warnings.contains(&w) {
            all_warnings.push(w);
        }
    }
    Ok(SpeechPreview {
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        mime: audio.mime,
        bytes: audio.bytes.len() as u64,
        voice: target.voice.clone(),
        voice_label: target.voice_label.clone(),
        role: target.role.clone(),
        provider_id: target.provider_id.clone(),
        provider_name: target.provider_name.clone(),
        provider_kind: target.provider_kind.clone(),
        target: target.target.clone(),
        source_label: target.source_label.clone(),
        format: audio.format.label().to_string(),
        warnings: all_warnings,
        audio_data_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyEngine;

    impl LocalTtsEngine for DummyEngine {
        fn synthesize(&self, _req: &SynthRequest) -> std::result::Result<SynthAudio, String> {
            Err("dummy".into())
        }

        fn supports_speed(&self) -> bool {
            false
        }

        fn idle_ttl(&self) -> Option<Duration> {
            Some(Duration::from_secs(300))
        }
    }

    fn cached_local(ttl: Option<Duration>, in_flight: usize, expired: bool) -> CachedLocal {
        let state = Arc::new(EngineUseState::new());
        state.in_flight.store(in_flight, Ordering::Release);
        if expired {
            *state.last_used.lock().unwrap() = Instant::now() - Duration::from_secs(10);
        }
        CachedLocal {
            key: "kivai_tts_moss_nano-test".into(),
            engine: Arc::new(DummyEngine),
            idle_ttl: ttl,
            use_state: state,
        }
    }

    #[test]
    fn idle_reaper_drops_an_expired_idle_engine() {
        let manager = Arc::new(SpeechManager::default());
        manager.inner.lock().unwrap().cache =
            Some(cached_local(Some(Duration::from_millis(1)), 0, true));
        assert!(!manager.reap_once());
        let inner = manager.inner.lock().unwrap();
        assert!(inner.cache.is_none());
        assert!(!inner.reaper_running);
    }

    #[test]
    fn idle_reaper_keeps_engine_with_in_flight_work() {
        let manager = Arc::new(SpeechManager::default());
        manager.inner.lock().unwrap().cache =
            Some(cached_local(Some(Duration::from_millis(1)), 1, true));
        assert!(manager.reap_once());
        assert!(manager.inner.lock().unwrap().cache.is_some());

        // 在途结束后下次检查再卸载。
        {
            let inner = manager.inner.lock().unwrap();
            let cache = inner.cache.as_ref().unwrap();
            cache.use_state.in_flight.store(0, Ordering::Release);
        }
        assert!(!manager.reap_once());
        assert!(manager.inner.lock().unwrap().cache.is_none());
    }

    #[test]
    fn engines_without_idle_ttl_are_never_reaped() {
        let manager = Arc::new(SpeechManager::default());
        manager.inner.lock().unwrap().cache = Some(cached_local(None, 0, true));
        assert!(!manager.reap_once());
        assert!(manager.inner.lock().unwrap().cache.is_some());
    }

    #[test]
    fn use_guard_touches_and_releases_in_flight_count() {
        let state = Arc::new(EngineUseState::new());
        state.in_flight.fetch_add(1, Ordering::AcqRel);
        *state.last_used.lock().unwrap() = Instant::now() - Duration::from_secs(10);
        drop(UseGuard { state: state.clone() });
        assert_eq!(state.in_flight.load(Ordering::Acquire), 0);
        assert!(*state.last_used.lock().unwrap() > Instant::now() - Duration::from_secs(5));
    }
}
