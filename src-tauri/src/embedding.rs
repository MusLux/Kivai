//! Embedding 的配置解析、批量调用和余弦计算。
//!
//! 这一层只做三件事：
//! 1. 从 `embedding_endpoints` 取当前配置，把 DPAPI 密文解成明文 Key；
//!    没配置时回落到随安装包分发的内置模型（见 [`builtin`]）。
//! 2. 调 `provider::embed`（或内置推理），并把返回的原始向量 **L2 归一化**
//!    后交给调用方；
//! 3. 算余弦（归一化之后就是点积）。
//!
//! 为什么归一化放在这里而不是 provider 里：OpenAI 和 Ollama 返回的向量尺度
//! 不一定一样，而 `memory_vectors` 里存的是「可以直接点积」的向量。存之前统一，
//! 比每次召回时再算一遍便宜，也保证两条协议写进去的数据能互相比较。

use crate::domain::{EmbeddingEndpoint, EndpointKind, Protocol};
use crate::error::{KivaiError, Result};
use crate::state::AppState;
use rusqlite::Connection;

pub mod builtin;

/// 最后一次 embedding 失败的原因。界面状态行要读它。
pub const LAST_ERROR_KEY: &str = "last_embedding_error";

/// 一批最多送多少条。
///
/// 本地 4B 模型一次跑几十条会很久，而做梦和回填都是后台任务，没有必要把一次
/// 请求撑到超时。16 条是「请求次数」和「单次时长」的折中。
pub const BATCH: usize = 16;

/// 解析好的 embedding 运行时配置。
#[derive(Debug, Clone)]
pub struct Runtime {
    /// 本地 / 云端 / 内置。内置不是「网络接入点」，`base_url`/`api_key` 都是空。
    pub kind: EndpointKind,
    pub base_url: String,
    pub protocol: Protocol,
    pub model: String,
    /// 配置里记录的维度。0 = 还没探过（正常保存流程会探出来）。
    pub dim: u32,
    pub api_key: String,
}

impl Runtime {
    /// 向量表里的 `model` 键。模型名 + 维度一起进键：同名模型换了维度（换了
    /// 服务商）时旧向量不能拿来算余弦。
    pub fn model_key(&self) -> String {
        format!("{}@{}", self.model, self.dim)
    }
}

/// 取当前配置。读不到 Key 时返回错误而不是空 Key：云端服务会给出一个更难懂的
/// 401，不如在这里把「DPAPI 解不开」说清楚。
///
/// ## 没配置接入点时回落到内置模型
///
/// 内置 `bge-small-zh-v1.5` 随安装包分发（见 [`builtin`]），所以「一条都没配」
/// 不再等于「做梦停摆」：有内置文件就直接用它。用户显式配了 Ollama / 云端时
/// 以用户的为准。
pub fn resolve(conn: &Connection) -> Result<Option<Runtime>> {
    let Some(row) = crate::db::get_embedding_endpoint(conn)? else {
        return Ok(builtin::available().then(builtin_runtime));
    };
    if row.kind == EndpointKind::Builtin {
        // 文件被删/装坏的机器上别硬报一个用不了的配置：返回 None，让做梦走
        // 「找不到可用的 embedding」那条明确的提示。
        return Ok(builtin::available().then(builtin_runtime));
    }
    let api_key = if row.api_key_enc.is_empty() {
        String::new()
    } else {
        crate::dpapi::unprotect(&row.api_key_enc)?
    };
    Ok(Some(Runtime {
        kind: row.kind,
        base_url: row.base_url,
        protocol: row.protocol,
        model: row.model,
        dim: row.dim,
        api_key,
    }))
}

fn builtin_runtime() -> Runtime {
    Runtime {
        kind: EndpointKind::Builtin,
        base_url: String::new(),
        protocol: Protocol::OpenAi,
        model: builtin::MODEL_NAME.to_string(),
        dim: builtin::DIM,
        api_key: String::new(),
    }
}

/// 当前实际会用内置模型吗（显式选了内置，或一条接入点都没配）。
pub fn using_builtin(conn: &Connection) -> bool {
    resolve(conn)
        .ok()
        .flatten()
        .is_some_and(|rt| rt.kind == EndpointKind::Builtin)
}

pub fn public(conn: &Connection) -> Result<Option<EmbeddingEndpoint>> {
    Ok(crate::db::get_embedding_endpoint(conn)?.map(|r| r.to_public()))
}

/// L2 归一化。零向量保持零向量（余弦会返回 0，不会除零）。
pub fn normalize(v: &[f32]) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= f32::EPSILON {
        return vec![0.0; v.len()];
    }
    v.iter().map(|x| x / norm).collect()
}

/// 余弦相似度。两边都必须是 [`normalize`] 归一化过的向量——这时余弦就是点积，
/// 不再重复算两遍范数和开平方。
///
/// 这是整个记忆模块的硬约定：`memory_vectors` 的写入只有 `embed_batch` 这一条
/// 路径，它在写之前统一归一化；`db::upsert_vector` 在 debug 构建里还会断言。
/// 非单位向量喂进来会得到超出 [-1, 1] 的值（这里 clamp 回来，但不纠正相对大小）。
/// 长度不一致或空向量记 0（老行为）。
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter()
        .zip(b)
        .map(|(x, y)| x * y)
        .sum::<f32>()
        .clamp(-1.0, 1.0)
}

/// 同簇判定的余弦阈值（**其它模型**，比如 bge-m3）。日常记忆换个说法重抽时，
/// 通常落在 0.85 以上。
const CLUSTER_COS: f32 = 0.86;

/// 深度层内部「说的是一件事」的合并阈值（其它模型），比日常聚类更严。
const MERGE_COS: f32 = 0.93;

/// 余弦阈值跟模型走。bge-small-zh-v1.5 是 4 层小模型，余弦分布和 bge-m3 差
/// 得很远：2026-11-06 在随包分发的 int8 导出上实测——
/// 同义改写 0.79–0.94，相关但不同的事实 0.62–0.83，无关 ≤0.60。
/// 直接套 0.86/0.93 的话几乎聚不出任何东西（全变成 chunk，fact 永远不出现）。
///
/// 取 0.84 / 0.90：0.84 能吃掉「几乎同义」而避开 0.83 那对「咖啡 vs 茶」；
/// 0.90 只合并措辞几乎一样的条目，宁可多留一条 chunk，也不把两件不同的事
/// 合成一个 fact。
///
/// 放在 embedding 层而不是梦境里：ETL、flush 的 add 合并、以及**整理时的跨层
/// 判重**（`commands::filter_deep_duplicates`）必须用同一份阈值。之前跨层判重
/// 写死 0.93，内置模型下会放过一批 ETL 之后还要合并的重复行。
pub fn cos_thresholds(model_key: &str) -> (f32, f32) {
    if model_key.starts_with(builtin::MODEL_NAME) {
        (0.84, 0.90)
    } else {
        (CLUSTER_COS, MERGE_COS)
    }
}

/// 调一次 embedding，返回归一化后的向量。
///
/// 维度校验在这里：配置里的 `dim` 非 0 时必须和返回一致。不一致通常意味着
/// 用户换了模型但没重新保存接入点——继续写会让新旧向量混在一张表里，余弦全错。
pub async fn embed_batch(
    http: &reqwest::Client,
    rt: &Runtime,
    texts: &[String],
) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let raw = if rt.kind == EndpointKind::Builtin {
        builtin::embed_batch(texts).await?
    } else {
        crate::provider::embed(
            http,
            rt.protocol,
            &rt.base_url,
            if rt.api_key.trim().is_empty() {
                None
            } else {
                Some(rt.api_key.as_str())
            },
            &rt.model,
            texts,
        )
        .await?
    };

    // 条数必须对得上：调用方按「第 i 条文本 ↔ 第 i 条向量」对齐（日常行的
    // `promoted_at`、深度条目的正文都靠这个对应关系）。少返回几条时如果继续
    // zip，后面的向量会整体错位，把 A 的记忆写成 B 的语义。
    if raw.len() != texts.len() {
        return Err(KivaiError::Msg(format!(
            "embedding 返回了 {} 条向量，请求了 {} 条。",
            raw.len(),
            texts.len()
        )));
    }
    let mut out = Vec::with_capacity(raw.len());
    for (i, v) in raw.iter().enumerate() {
        if v.is_empty() {
            return Err(KivaiError::Msg(format!(
                "embedding 第 {} 条返回了空向量",
                i + 1
            )));
        }
        if rt.dim > 0 && v.len() as u32 != rt.dim {
            return Err(KivaiError::Msg(format!(
                "embedding 维度不一致：接入点记的是 {} 维，模型返回 {} 维。\
                 换过模型的话，到设置里重新保存一次 embedding 接入点。",
                rt.dim,
                v.len()
            )));
        }
        out.push(normalize(v));
    }
    Ok(out)
}

/// 把一条文本算成查询向量。**深度 AI 关着时一条请求都不发。**
///
/// 失败不向上抛：召回是锦上添花，失败要降级到关键词，而不是让这一轮对话发不出去。
/// 但失败原因会写进 meta，设置页的状态行看得见。
pub async fn query_vector(state: &AppState, text: &str) -> Option<Vec<f32>> {
    if text.trim().is_empty() {
        return None;
    }
    let rt = match state.with_db(|conn| {
        if !crate::memory::long_term_is_live(conn) {
            return Ok(None);
        }
        resolve(conn)
    }) {
        Ok(v) => v?,
        Err(e) => {
            record_error(state, &format!("读 embedding 配置失败：{e}"));
            return None;
        }
    };
    let texts = vec![text.to_string()];
    match embed_batch(&state.http, &rt, &texts).await {
        Ok(mut v) => v.pop(),
        Err(e) => {
            record_error(state, &e.to_string());
            None
        }
    }
}

pub fn record_error(state: &AppState, msg: &str) {
    let _ = state.with_db(|conn| crate::db::set_meta(conn, LAST_ERROR_KEY, msg));
}

pub fn clear_error(conn: &Connection) {
    let _ = crate::db::set_meta(conn, LAST_ERROR_KEY, "");
}

pub fn last_error(conn: &Connection) -> Option<String> {
    crate::db::get_meta(conn, LAST_ERROR_KEY)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 老实现：点积除以两边范数。点积版的输入如果确实是单位向量，结果就该和它一致。
    fn reference_cosine(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        if na <= f32::EPSILON || nb <= f32::EPSILON {
            0.0
        } else {
            dot / (na * nb)
        }
    }

    #[test]
    fn dot_only_matches_reference_for_normalized_vectors() {
        // 固定种子的伪随机，不引第三方依赖。
        let mut seed = 12345u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
        };
        let a = normalize(&(0..768).map(|_| next()).collect::<Vec<_>>());
        let b = normalize(&(0..768).map(|_| next()).collect::<Vec<_>>());
        let diff = (cosine(&a, &b) - reference_cosine(&a, &b)).abs();
        assert!(diff < 1e-5, "点积和余弦差 {diff}");
    }

    #[test]
    fn mismatched_or_empty_vectors_score_zero() {
        assert_eq!(cosine(&[1.0], &[1.0, 0.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn zero_vector_scores_zero() {
        let zero = vec![0.0; 4];
        let v = normalize(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(cosine(&zero, &v), 0.0);
    }
}
