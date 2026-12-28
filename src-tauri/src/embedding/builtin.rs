//! 内置 embedding 模型：`bge-small-zh-v1.5`（int8 ONNX）+ ONNX Runtime。
//!
//! ## 为什么要内置
//!
//! embedding 是记忆系统的地基。让它依赖「用户先装 Ollama」或「云端账户还有
//! 余额」，等于让做梦随时停摆——而这两件事用户都没法在 Kivai 里控制。这个
//! 模型只有 24MB、纯 CPU 推理、一条短文本几毫秒，和聊天模型完全不是一个量级，
//! 完全塞得进安装包（2026-11-06 定的）。
//!
//! 它是**兜底**：用户配了 Ollama / 云端接入点时用用户的，没配就用这里；用户在
//! 设置里显式选「内置」也走这里。
//!
//! ## 文件
//!
//! 都在 `resources/embedding/`（安装后是资源目录下的 `embedding/`）：
//! - `model_quantized.onnx`：`Xenova/bge-small-zh-v1.5` 的 int8 量化导出
//! - `tokenizer.json`：同一个仓库的 HuggingFace tokenizer
//! - `onnxruntime.dll` / `onnxruntime_providers_shared.dll`：ORT 1.22.1
//!
//! ## 推理只做三件事
//!
//! WordPiece 分词 → BERT 前向 → 取 `[CLS]`。BGE 官方用法就是 CLS pooling
//! （不是 mean pooling）；L2 归一化在 `embedding` 那一层统一做，这里返回原始
//! 的 512 维向量。
//!
//! ## 阈值是跟着这个模型量的
//!
//! 0.84 / 0.90 那两个聚类阈值是在这个 int8 模型上实测的（见 `deep::dream`），
//! 和 bge-m3 那一套不通用。换模型要重新量，别只改名字。

use crate::error::{KivaiError, Result};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// 模型名。它同时是 `memory_vectors.model` 的一部分（`model@dim`），换模型
/// 就等于让旧向量全部失效——这是有意的，不同模型的余弦不可比。
pub const MODEL_NAME: &str = "bge-small-zh-v1.5";
/// bge-small-zh-v1.5 的隐藏层维度。
pub const DIM: u32 = 512;
/// BGE 的训练上下文长度。更长的文本截断（日常记忆本来就是短句）。
const MAX_TOKENS: usize = 512;

const MODEL_FILE: &str = "model_quantized.onnx";
const TOKENIZER_FILE: &str = "tokenizer.json";
const DLL_FILE: &str = "onnxruntime.dll";

/// 安装后的资源目录（`<资源目录>/embedding`）。由 `lib.rs` 的 setup 写进来。
///
/// 开发态没走 setup 时它可能是空的，`dir()` 还有几个兜底候选。
static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// ONNX Runtime 环境。**全进程只能建一个**（ort 自己会拒绝第二个环境），
/// 所以单独放在这里，不跟模型加载成功与否绑定：模型文件坏了的话，下一次
/// 重试只需要重建 Session，不会撞上「环境已存在」。
static ENV: OnceLock<ort::environment::Environment> = OnceLock::new();

/// 模型本体。`None` = 还没加载或上次加载失败（失败不缓存，下次重试）。
static MODEL: OnceLock<Mutex<Option<Model>>> = OnceLock::new();

struct Model {
    session: ort::session::Session,
    tokenizer: tokenizers::Tokenizer,
    /// 这个 ONNX 图要不要 `token_type_ids` 输入。BGE 的导出一般都要（全零），
    /// 但别写死：换一份导出时少喂/多喂一个输入都会直接报错。
    needs_token_type_ids: bool,
}

/// `lib.rs` 启动时调一次，告诉这里模型装在哪。
pub fn set_resource_dir(dir: PathBuf) {
    let _ = RESOURCE_DIR.set(dir);
}

/// 模型目录：按顺序找第一个三个文件都齐的目录。
///
/// 候选里带 `CARGO_MANIFEST_DIR` 是给 `cargo run` / 测试用的——开发态还没
/// 经过安装，资源目录不一定是 `target/debug`。这个路径只在开发机上存在，
/// 装到用户机器上时前面的候选会命中。
pub fn dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        if FORCE_UNAVAILABLE.with(|f| f.get()) {
            return None;
        }
    }
    candidate_dirs().into_iter().find(|d| {
        d.join(MODEL_FILE).is_file()
            && d.join(TOKENIZER_FILE).is_file()
            && d.join(DLL_FILE).is_file()
    })
}

/// `dir()` 和语音引擎共用的候选目录，按优先级排。
fn candidate_dirs() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(d) = RESOURCE_DIR.get() {
        candidates.push(d.clone());
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/embedding"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.join("embedding"));
        candidates.push(parent.join("resources/embedding"));
    }
    candidates
}

/// 内置模型是不是可用（三个文件都在）。**不加载模型**：`resolve` 每次做梦
/// 都会调它，加载一次要几百毫秒，不该放在配置解析里。
pub fn available() -> bool {
    dir().is_some()
}

#[cfg(test)]
std::thread_local! {
    /// 测试用：让**当前线程**把「模型文件不存在」当成事实。验证「没配置接入点、
    /// 内置又不可用」时的失败路径要用它——测试机上 `resources/embedding` 是齐的，
    /// 不这么做 `dream_now` 会真的走内置推理。
    ///
    /// 用 thread-local 而不是全局：Rust 测试默认多线程并行，全局开关会让
    /// 真正跑推理的那几个测试时灵时不灵。
    static FORCE_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 见 [`FORCE_UNAVAILABLE`]。守卫析构时自动还原，测试中途 panic 也不会漏。
#[cfg(test)]
pub struct ForceUnavailable;

#[cfg(test)]
impl Drop for ForceUnavailable {
    fn drop(&mut self) {
        FORCE_UNAVAILABLE.with(|f| f.set(false));
    }
}

#[cfg(test)]
pub fn force_unavailable() -> ForceUnavailable {
    FORCE_UNAVAILABLE.with(|f| f.set(true));
    ForceUnavailable
}

/// 算一批文本的原始向量（未归一化）。调用方负责归一化与维度校验。
pub async fn embed_batch(texts: &[String]) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let texts = texts.to_vec();
    tokio::task::spawn_blocking(move || embed_blocking(&texts))
        .await
        .map_err(|e| KivaiError::Msg(format!("内置 embedding 线程异常：{e}")))?
}

/// 保存接入点前的自检。返回维度；失败时错误信息直接给用户看。
pub async fn probe() -> Result<u32> {
    let one = vec!["Kivai 内置 embedding 自检".to_string()];
    let vs = embed_batch(&one).await?;
    let dim = vs.first().map(|v| v.len()).unwrap_or(0);
    if dim == 0 {
        return Err(KivaiError::Msg("内置 embedding 返回了空向量。".into()));
    }
    Ok(dim as u32)
}

fn embed_blocking(texts: &[String]) -> Result<Vec<Vec<f32>>> {
    let cell = MODEL.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .map_err(|_| KivaiError::Msg("内置 embedding 的模型锁被破坏了。".into()))?;
    if guard.is_none() {
        *guard = Some(load()?);
    }
    let model = guard.as_mut().expect("上面刚保证不是 None");
    let mut out = Vec::with_capacity(texts.len());
    for text in texts {
        out.push(embed_one(model, text)?);
    }
    Ok(out)
}

fn load() -> Result<Model> {
    let dir = dir().ok_or_else(|| {
        KivaiError::Msg(format!(
            "内置 embedding 模型文件缺失（找过资源目录和程序目录下的 `embedding/`）。\
             重新安装 Kivai，或到「设置 → 深度设置」改用本地 / 云端 embedding 接入点。"
        ))
    })?;

    let env = environment(&dir)?;
    // 只给 2 个线程：做梦是后台任务，不该跟聊天抢满 CPU。这个模型很小，
    // 2 线程跑 50 条短文本也在一秒内。
    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 4))
        .unwrap_or(2);
    let session = ort::session::Session::builder(env)
        .map_err(|e| KivaiError::Msg(format!("创建内置 embedding 会话失败：{e}")))?
        .with_intra_threads(threads)
        .map_err(|e| KivaiError::Msg(format!("设置内置 embedding 线程数失败：{e}")))?
        .commit_from_file(dir.join(MODEL_FILE))
        .map_err(|e| {
            KivaiError::Msg(format!(
                "加载内置 embedding 模型失败（{}）：{e}",
                dir.join(MODEL_FILE).display()
            ))
        })?;

    let mut tokenizer = tokenizers::Tokenizer::from_file(dir.join(TOKENIZER_FILE))
        .map_err(|e| KivaiError::Msg(format!("加载内置 embedding 分词器失败：{e}")))?;
    tokenizer
        .with_truncation(Some(tokenizers::TruncationParams {
            max_length: MAX_TOKENS,
            ..Default::default()
        }))
        .map_err(|e| KivaiError::Msg(format!("设置内置 embedding 截断长度失败：{e}")))?;

    let needs_token_type_ids = session
        .inputs()
        .iter()
        .any(|i| i.name() == "token_type_ids");
    if !session.inputs().iter().any(|i| i.name() == "input_ids") {
        return Err(KivaiError::Msg(
            "内置 embedding 模型的输入里没有 `input_ids`，这份 ONNX 导出不对。".into(),
        ));
    }

    Ok(Model {
        session,
        tokenizer,
        needs_token_type_ids,
    })
}

/// 语音引擎复用的 ONNX Runtime 环境。
///
/// ort 全进程只允许建一个环境，所以语音这边**只能**拿 embedding 这一份：自己
/// 再 `init_from` 一次会直接报「环境已存在」。DLL 也在同一个资源目录里——语音
/// 插件只带模型，不带运行库。
pub(crate) fn voice_environment() -> Result<&'static ort::environment::Environment> {
    // 已经建过环境就直接复用，不管 embedding 的模型文件在不在：语音只要 DLL。
    if let Some(env) = ENV.get() {
        return Ok(env);
    }
    let dir = candidate_dirs()
        .into_iter()
        .find(|d| d.join(DLL_FILE).is_file())
        .ok_or_else(|| {
            KivaiError::Msg(
                "ONNX Runtime 运行库缺失（资源目录里没有 onnxruntime.dll）。\
                 语音识别和 embedding 共用它，重新安装 Kivai 即可恢复。"
                    .into(),
            )
        })?;
    environment(&dir)
}

fn environment(dir: &Path) -> Result<&'static ort::environment::Environment> {
    if let Some(env) = ENV.get() {
        return Ok(env);
    }
    let dll = dir.join(DLL_FILE);
    let env = ort::init_from(&dll)
        .map_err(|e| {
            KivaiError::Msg(format!(
                "加载 ONNX Runtime 失败（{}）：{e}",
                dll.display()
            ))
        })?
        .build()
        .map_err(|e| KivaiError::Msg(format!("创建 ONNX Runtime 环境失败：{e}")))?;
    let _ = ENV.set(env);
    Ok(ENV.get().expect("刚设置过"))
}

/// 一条文本 → [CLS] 向量。
fn embed_one(model: &mut Model, text: &str) -> Result<Vec<f32>> {
    let enc = model
        .tokenizer
        .encode(text, true)
        .map_err(|e| KivaiError::Msg(format!("内置 embedding 分词失败：{e}")))?;
    let ids: Vec<i64> = enc.get_ids().iter().map(|&x| x as i64).collect();
    let mask: Vec<i64> = enc.get_attention_mask().iter().map(|&x| x as i64).collect();
    let n = ids.len();
    if n == 0 {
        return Err(KivaiError::Msg("内置 embedding 分出了 0 个 token。".into()));
    }

    let shape = vec![1i64, n as i64];
    let ids_t = ort::value::Tensor::<i64>::from_array((shape.clone(), ids))
        .map_err(|e| KivaiError::Msg(format!("内置 embedding 构造 input_ids 失败：{e}")))?;
    let mask_t = ort::value::Tensor::<i64>::from_array((shape.clone(), mask))
        .map_err(|e| KivaiError::Msg(format!("内置 embedding 构造 attention_mask 失败：{e}")))?;

    let mut feeds: Vec<(&str, ort::session::SessionInputValue<'_>)> = Vec::with_capacity(3);
    feeds.push(("input_ids", ids_t.into()));
    feeds.push(("attention_mask", mask_t.into()));
    if model.needs_token_type_ids {
        let tt = ort::value::Tensor::<i64>::from_array((shape, vec![0i64; n]))
            .map_err(|e| KivaiError::Msg(format!("内置 embedding 构造 token_type_ids 失败：{e}")))?;
        feeds.push(("token_type_ids", tt.into()));
    }

    let outputs = model
        .session
        .run(feeds)
        .map_err(|e| KivaiError::Msg(format!("内置 embedding 推理失败：{e}")))?;
    let out = outputs.get("last_hidden_state").ok_or_else(|| {
        KivaiError::Msg("内置 embedding 的输出里没有 `last_hidden_state`。".into())
    })?;
    let (_, data) = out
        .try_extract_tensor::<f32>()
        .map_err(|e| KivaiError::Msg(format!("读取内置 embedding 输出失败：{e}")))?;
    if data.len() < DIM as usize {
        return Err(KivaiError::Msg(format!(
            "内置 embedding 输出维度不对：期望 {DIM}，实际 {}。",
            data.len()
        )));
    }
    // batch=1、序列以 [CLS] 开头：前 DIM 个数就是 CLS 的隐藏状态。
    Ok(data[..DIM as usize].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 资源文件在仓库里就该是齐的。缺了的话内置兜底是静默失效的——做梦只会说
    /// 「找不到可用的 embedding」，不会指出是哪个文件丢了，用户很难查到原因。
    #[test]
    fn bundled_model_files_exist() {
        let dir = dir().expect("resources/embedding 里应当有模型、分词器和 ORT DLL");
        for f in [MODEL_FILE, TOKENIZER_FILE, DLL_FILE] {
            assert!(dir.join(f).is_file(), "缺少 {}", dir.join(f).display());
        }
    }

    /// 真正的推理冒烟测试。**在 CI/普通 `cargo test` 里也跑**：它验证的是
    /// 「这份 ONNX + 这个 ORT DLL 能加载、能出一个 512 维向量」，正是换模型/
    /// 换 DLL 时最容易坏的地方。
    #[test]
    fn embeds_a_sentence_into_512_dimensions() {
        let vs = embed_blocking(&["用户的主力语言是 Rust".to_string()]).expect("内置模型应当能跑");
        assert_eq!(vs.len(), 1);
        assert_eq!(vs[0].len(), DIM as usize);
        assert!(vs[0].iter().any(|x| x.abs() > f32::EPSILON), "不该是零向量");
    }
}
