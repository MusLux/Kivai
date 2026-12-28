//! 文字识别（OCR）。
//!
//! 没有总开关（2026-12-15 用户定）：配了哪个提供方就用哪个。
//!
//! - **本机识别包**：普通扩展插件（清单 `ocr` 块 + `ocr.text` 授权），推理
//!   引擎在宿主里。插件只提供 `.onnx` 和字典，不运行代码；图片只在内存里，
//!   不落盘、不出网。它受深度AI 总开关约束（插件要先加载）。
//! - **云端视觉模型**：宿主级提供方，复用 AI 模型页里配好的、支持图片输入的
//!   OpenAI 兼容对话模型（[`cloud`]）。不走插件授权，也不受深度AI 总开关
//!   影响；图片会发送到该接入点，**不再只在本机完成**。
//!
//! 自动选择时本机优先，云端排在最后；用户也可以在「模型 → 文字识别/视觉模型」
//! 卡片里显式指定用哪一个。
//! 识别入口有三处：`kivai_ocr_image` 工具、PDF 附件里没有文字层的页、
//! `kivai_read_file` 读 PDF 时的同一条解析逻辑。三处共用 [`PageOcr`]。
//!
//! 附件命令没有 session id，所以这里一律只在**全局扩展目录**里找插件
//! （`access_and_packages(state, None)`）。包放在哪个模块下都行——模块只是
//! 面板的分组，扩展本身都是全局的；识别包和本地语音插件同级。

mod cloud;
mod ppocr;

use crate::deep::extension::capability;
use crate::deep::extension::manifest::{Capability, OcrSpec};
use crate::document::PageOcr;
use crate::error::KivaiError;
use crate::state::AppState;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::State;

/// 用户**显式选择**的提供方 id（扩展 id）。空 = 自动挑第一个可用的。
const META_ACTIVE_PROVIDER: &str = "ocr_active_provider";
/// 云端提供方的固定 id。和语音一样，只有一个云端槽位。
const CLOUD_PROVIDER_ID: &str = "cloud";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrProviderStatus {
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
    /// 不可用时的原因，直接给界面显示。
    pub reason: String,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrStatus {
    pub available: bool,
    /// 没有可用提供方时的整体说明。
    pub reason: String,
    pub active_provider_id: Option<String>,
    pub providers: Vec<OcrProviderStatus>,
}

/// 提供方背后到底是本机模型、云端模型，还是配置失效后只剩一行状态。
enum ProviderBackend {
    /// 扩展 id + 清单哈希；清单改了旧引擎自动作废。
    Local {
        key: String,
        spec: OcrSpec,
        root: PathBuf,
    },
    Cloud(cloud::CloudConfig),
    /// 状态行还在（详情要显示原因），但不能真的识别。
    Unavailable,
}

struct ResolvedProvider {
    status: OcrProviderStatus,
    backend: ProviderBackend,
}

/// 进程内缓存的识别引擎。模型只有二十来 MB，但三个 ONNX 会话建起来也值得
/// 缓存；键同语音：扩展 id + 清单哈希。
#[derive(Default)]
pub struct OcrManager {
    cache: Mutex<Option<CachedEngine>>,
}

struct CachedEngine {
    key: String,
    engine: Arc<dyn PageOcr>,
}

impl OcrManager {
    fn service(
        &self,
        key: &str,
        spec: &OcrSpec,
        root: &PathBuf,
    ) -> Result<Arc<dyn PageOcr>, KivaiError> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| KivaiError::Msg("识别引擎的内部锁坏了，重启 Kivai 后再试。".into()))?;
        if let Some(cached) = cache.as_ref() {
            if cached.key == key {
                return Ok(cached.engine.clone());
            }
        }
        let engine: Arc<dyn PageOcr> = Arc::new(ppocr::PpOcr::new(spec.clone(), root.clone()));
        *cache = Some(CachedEngine {
            key: key.to_string(),
            engine: engine.clone(),
        });
        Ok(engine)
    }

    pub fn clear_engine(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            *cache = None;
        }
    }
}

/// 把本地识别插件读一遍。走和平常一样的扩展加载（`host::access_and_packages`）：
/// 关联 > 全局扩展目录 > 安装目录的优先级、移除名单全都照旧；`built_in`
/// 不参与任何判断。
fn collect_local_providers(
    state: &AppState,
) -> Result<(Vec<ResolvedProvider>, String), KivaiError> {
    let deep_on = state.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
    if !deep_on {
        return Ok((
            Vec::new(),
            "深度AI 已关闭：打开深度AI 后本地识别插件才会加载。".into(),
        ));
    }

    let ctx = crate::deep::extension::host::access_and_packages(state, None)?;
    let grants = state.with_db(|conn| capability::grants_for(conn, &ctx.packages))?;

    let mut out = Vec::new();
    for package in &ctx.packages {
        let Some(spec) = package.manifest.ocr.clone() else {
            continue;
        };
        let enabled = ctx.enabled_plugins.contains(package.id());
        let granted = grants
            .get(package.id())
            .map(|set| set.contains(&Capability::OcrText))
            .unwrap_or(false);
        let files = [
            ("检测模型", &spec.det),
            ("方向模型", &spec.cls),
            ("识别模型", &spec.rec),
            ("识别字典", &spec.dict),
        ];

        let (available, reason) = if !enabled {
            (false, "插件未开启".to_string())
        } else if !granted {
            (false, "还没有授权「文字识别」".to_string())
        } else if let Some((label, path)) = files
            .iter()
            .find(|(_, path)| !package.root.join(*path).is_file())
        {
            (
                false,
                format!("{label}文件不存在：{}", package.root.join(*path).display()),
            )
        } else {
            (true, String::new())
        };

        out.push(ResolvedProvider {
            status: OcrProviderStatus {
                id: package.id().to_string(),
                kind: "localPlugin".into(),
                name: package.manifest.name.clone(),
                detail: None,
                endpoint_kind: None,
                extension_id: Some(package.id().to_string()),
                available,
                reason,
                active: false,
            },
            backend: ProviderBackend::Local {
                key: format!("{}-{}", package.id(), package.manifest_hash),
                spec,
                root: package.root.clone(),
            },
        });
    }

    let local_reason = if out.is_empty() {
        "还没有文字识别插件。到扩展面板安装一个提供文字识别能力的插件并开启后就能用了。".into()
    } else if out.iter().all(|provider| !provider.status.available) {
        out.iter()
            .find(|provider| !provider.status.reason.is_empty())
            .map(|provider| provider.status.reason.clone())
            .unwrap_or_else(|| "文字识别插件还没准备好。".into())
    } else {
        String::new()
    };

    Ok((out, local_reason))
}

/// 云端提供方。**始终在列表最后**：自动选择时先找本机，只有本机不可用才落到
/// 云端。云端不是扩展插件，所以不管深度AI 开关，也不看包授权。
fn collect_cloud_provider(state: &AppState) -> Result<(ResolvedProvider, String), KivaiError> {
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
    Ok((
        ResolvedProvider {
            status: OcrProviderStatus {
                id: CLOUD_PROVIDER_ID.into(),
                kind: "cloud".into(),
                name: "云端文字识别".into(),
                detail,
                endpoint_kind,
                extension_id: None,
                available,
                reason: cloud_reason.clone(),
                active: false,
            },
            backend,
        },
        cloud_reason,
    ))
}

/// 本机插件 + 云端提供方。整体说明只在两边都不可用时给；具体原因在详情里
/// 分提供方展示。
fn collect_providers(
    state: &AppState,
) -> Result<(Vec<ResolvedProvider>, String), KivaiError> {
    let (mut out, local_reason) = collect_local_providers(state)?;
    let (cloud_provider, cloud_reason) = collect_cloud_provider(state)?;
    out.push(cloud_provider);

    let global_reason = if out.iter().any(|provider| provider.status.available) {
        String::new()
    } else {
        match (local_reason.is_empty(), cloud_reason.is_empty()) {
            (false, false) => format!(
                "本机文字识别：{local_reason}；云端文字识别：{cloud_reason}"
            ),
            (false, true) => local_reason,
            (true, false) => cloud_reason,
            (true, true) => "没有可用的文字识别提供方。".into(),
        }
    };
    Ok((out, global_reason))
}

fn build_status(state: &AppState) -> Result<OcrStatus, KivaiError> {
    let preference = state
        .with_db(|conn| crate::db::get_meta(conn, META_ACTIVE_PROVIDER))?
        .filter(|id| !id.trim().is_empty());

    let (mut providers, global_reason) = collect_providers(state)?;
    let active = preference
        .clone()
        .filter(|id| {
            providers
                .iter()
                .any(|provider| provider.status.available && &provider.status.id == id)
        })
        .or_else(|| {
            providers
                .iter()
                .find(|provider| provider.status.available)
                .map(|provider| provider.status.id.clone())
        });
    for provider in &mut providers {
        provider.status.active = active.as_deref() == Some(provider.status.id.as_str());
    }

    let available = active.is_some();
    let reason = if available {
        String::new()
    } else {
        global_reason
    };

    Ok(OcrStatus {
        available,
        reason,
        active_provider_id: active,
        providers: providers
            .into_iter()
            .map(|provider| provider.status)
            .collect(),
    })
}

/// 当前可用的识别引擎。没有可用提供方、或插件刚被关掉时返回 `None`。
///
/// 这是**同步**函数：只查库、扫目录、构造一个惰性引擎，真正载入模型发生在
/// 第一次 [`PageOcr::recognize`]（已经在解析的阻塞线程里）。附件命令可以直接
/// 在异步线程上调用它，不会把大模型读盘塞进命令线程。
pub fn active_service(state: &AppState) -> Result<Option<Arc<dyn PageOcr>>, KivaiError> {
    let status = build_status(state)?;
    if !status.available {
        return Ok(None);
    }
    let Some(id) = status.active_provider_id else {
        return Ok(None);
    };
    let (providers, _) = collect_providers(state)?;
    let Some(provider) = providers
        .into_iter()
        .find(|provider| provider.status.id == id && provider.status.available)
    else {
        return Ok(None);
    };
    match provider.backend {
        ProviderBackend::Local { key, spec, root } => {
            let engine = state.ocr.service(&key, &spec, &root)?;
            Ok(Some(engine))
        }
        ProviderBackend::Cloud(config) => {
            Ok(Some(Arc::new(cloud::CloudOcr::new(config))))
        }
        ProviderBackend::Unavailable => Ok(None),
    }
}

// ─────────────────────────── 命令 ───────────────────────────

#[tauri::command]
pub async fn ocr_status(state: State<'_, AppState>) -> Result<OcrStatus, KivaiError> {
    build_status(&state)
}

/// 「刷新一下」：重新扫插件并丢掉已载入的引擎。
///
/// 缓存键只看扩展 id + 清单哈希，看不到模型文件被替换，所以刷新时主动清一次。
#[tauri::command]
pub async fn ocr_rescan(state: State<'_, AppState>) -> Result<OcrStatus, KivaiError> {
    state.ocr.clear_engine();
    build_status(&state)
}

#[tauri::command]
pub async fn ocr_select_provider(
    state: State<'_, AppState>,
    provider_id: Option<String>,
) -> Result<OcrStatus, KivaiError> {
    let preference = provider_id.filter(|id| !id.trim().is_empty());
    if let Some(id) = &preference {
        let (providers, _) = collect_providers(&state)?;
        if !providers
            .iter()
            .any(|provider| provider.status.available && &provider.status.id == id)
        {
            return Err(KivaiError::Msg("这个文字识别提供方当前不可用。".into()));
        }
    }
    // 只记用户的**显式选择**。传 `None` = 恢复「自动挑一个」。
    state.with_db(|conn| {
        crate::db::set_meta(
            conn,
            META_ACTIVE_PROVIDER,
            preference.as_deref().unwrap_or(""),
        )
    })?;
    build_status(&state)
}

/// 「测试识别」的结果：给设置页看一眼识别质量和耗时，不写库、不落盘。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrTestResult {
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// 读文件、解码、识别加起来的时间。
    pub elapsed_ms: u64,
    pub total_chars: usize,
    /// 预览用文本；超过上限时只给前 [`TEST_MAX_CHARS`] 字。
    pub text: String,
    pub truncated: bool,
}

/// 测试识别最多返回的字数。和 `kivai_ocr_image` 一样，界面预览不需要更多。
const TEST_MAX_CHARS: usize = 50_000;
/// 首次测试要载入三个模型，给足时间；正常图片远小于这个数。
const TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// 设置页的「测试识别」：用户亲手挑一张图，用当前选中的识别包识别一次。
///
/// 和附件一样，路径来自用户自己的文件选择器，所以**不查工作目录**。图片只读
/// 进内存，识别完就丢；不写库、不落盘、不出网。结果不交给模型，只回给设置页。
#[tauri::command]
pub async fn ocr_test_image(
    state: State<'_, AppState>,
    path: String,
) -> Result<OcrTestResult, KivaiError> {
    let Some(engine) = active_service(&state)? else {
        let status = build_status(&state)?;
        let reason = if status.reason.trim().is_empty() {
            "文字识别当前不可用：到「设置 → 模型 → 文字识别/视觉模型」里配置本机识别包\
             或云端视觉模型。"
                .to_string()
        } else {
            status.reason
        };
        return Err(KivaiError::Msg(reason));
    };

    let file = PathBuf::from(path.trim());
    if file.as_os_str().is_empty() {
        return Err(KivaiError::Msg("没有选择图片。".into()));
    }
    let meta = std::fs::metadata(&file).map_err(|e| {
        KivaiError::Msg(format!("读不到图片「{}」的信息：{e}", file.display()))
    })?;
    if !meta.is_file() {
        return Err(KivaiError::Msg(format!(
            "「{}」不是文件。",
            file.display()
        )));
    }
    if meta.len() > crate::capture::MAX_FILE_BYTES {
        return Err(KivaiError::Msg(format!(
            "图片有 {}，超过上限 {}。先缩小它再试。",
            crate::tools::human_size(meta.len()),
            crate::tools::human_size(crate::capture::MAX_FILE_BYTES)
        )));
    }

    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.display().to_string());
    let started = Instant::now();
    let joined = tokio::task::spawn_blocking(move || -> Result<OcrTestResult, String> {
        let bytes = std::fs::read(&file)
            .map_err(|e| format!("读不了「{}」：{e}", file.display()))?;
        let image = crate::capture::decode_image_for_ocr(&name, &bytes)
            .map_err(|e| e.message().to_string())?;
        let (width, height) = (image.width(), image.height());
        let text = engine.recognize(&image)?;
        let text = text.trim().to_string();
        let total_chars = text.chars().count();
        let truncated = total_chars > TEST_MAX_CHARS;
        let text = if truncated {
            text.chars().take(TEST_MAX_CHARS).collect()
        } else {
            text
        };
        Ok(OcrTestResult {
            name,
            width,
            height,
            elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            total_chars,
            text,
            truncated,
        })
    });

    match tokio::time::timeout(TEST_TIMEOUT, joined).await {
        Ok(Ok(Ok(result))) => Ok(result),
        Ok(Ok(Err(e))) => Err(KivaiError::Msg(e)),
        Ok(Err(join_err)) => Err(KivaiError::Msg(format!(
            "识别的线程异常结束（{join_err}），这次没有结果。"
        ))),
        Err(_) => Err(KivaiError::Msg(format!(
            "识别超过 {} 秒还没回来。图片可能太大，先缩小它再试。",
            TEST_TIMEOUT.as_secs()
        ))),
    }
}
