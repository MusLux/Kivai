//! 统一错误类型。
//!
//! 前端拿到的永远是 `{message}` 形状的字符串，所以这里把各种底层错误都收敛成
//! 一句人话，而不是把 `rusqlite` / `reqwest` 的原始 Debug 输出甩给用户。

use serde::{Serialize, Serializer};

/// 一次 HTTP 失败属于哪一类。
///
/// 判据**只算一次**（在 [`crate::provider::http_failure`] 里），命令层、能力缓存、
/// 溢出恢复都读这个结论，不再从错误文案里反解状态码。之前 `http_status_of` 那种
/// 「从人话里抠数字」的写法，改一句文案就会让能力缓存失效，而且拿不到响应头。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FailureKind {
    /// 这个模型根本不能聊天（400/404/422，且不是工具/Key/余额/上下文/审核）。
    ModelUnavailable,
    /// 上下文超出模型窗口。可以用压缩恢复，或者至少给一句可操作的话。
    ContextOverflow,
    /// 限流（429），可以等一会儿再试。
    RateLimited,
    /// 余额/配额用尽（402 或 429 里的额度类说法），重试没用。
    QuotaExhausted,
    /// 认证/权限（401/403）。
    Auth,
    /// 其它（网络、5xx、请求形状……）。也是默认值：没有结构化错误时都算这一类。
    #[default]
    Other,
}

#[derive(Debug, thiserror::Error)]
pub enum KivaiError {
    /// 已经是一句可以给用户看的话
    #[error("{0}")]
    Msg(String),

    /// 服务商返回了非 2xx 的状态码。
    ///
    /// 和 [`KivaiError::Msg`] 的区别只在**结构**：`message` 仍然是给用户看的那句话
    /// （`Display` 和 `Serialize` 都走它，界面和 IPC 一个字不变），而状态码、
    /// `Retry-After`、响应体和分类留给上层做判断。命令层把错误压成字符串之前，
    /// 需要先把 `failure_kind()` 取走。
    #[error("{message}")]
    HttpStatus {
        status: u16,
        retry_after_ms: Option<u64>,
        body: String,
        message: String,
        kind: FailureKind,
    },

    /// 流已经开始之后出的错（断网、读流失败、流里夹着服务商报错……）。
    ///
    /// `partial` 是出错之前**已经吐出来的正文**。它必须跟着错误一起走：命令层
    /// 拿它落库，用户重开界面后还能看到那半截回答，也能从这里「继续」。
    /// 之前这里只有 `Msg`，累计的正文在 provider 函数里跟着 `Err` 一起被丢掉，
    /// 表现就是「断网后刚才流出来的全部消失」。
    #[error("{msg}")]
    Stream {
        msg: String,
        partial: String,
        /// 流内错误没有 HTTP 状态码，分类只能靠服务商原话（见
        /// [`crate::provider::classify_stream_failure`]）。没有结构化线索时是 `Other`。
        kind: FailureKind,
    },

    #[error("本地数据库出错：{0}")]
    Db(#[from] rusqlite::Error),

    #[error("{0}")]
    Http(#[from] reqwest::Error),

    #[error("返回的数据看不懂：{0}")]
    Json(#[from] serde_json::Error),

    #[error("文件读写失败：{0}")]
    Io(#[from] std::io::Error),
}

impl Serialize for KivaiError {
    // 这里必须写全 `std::result::Result`：下面那个 `Result<T>` 别名只有一个泛型参数，
    // 直接用会把返回类型解析成 `Result<S::Ok, KivaiError>`。
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

pub type Result<T> = std::result::Result<T, KivaiError>;

impl KivaiError {
    /// 流开始之后失败：把已经累计的正文一起带上（见 [`KivaiError::Stream`]）。
    ///
    /// 没有分类线索时用这个；服务商在流里明确报了可识别的错，用
    /// [`Self::stream_kind`]。
    pub fn stream(msg: impl Into<String>, partial: impl Into<String>) -> Self {
        Self::stream_kind(msg, partial, FailureKind::Other)
    }

    /// 同上，但带上服务商原话能确定的分类（目前主要是上下文溢出/额度/限流）。
    pub fn stream_kind(
        msg: impl Into<String>,
        partial: impl Into<String>,
        kind: FailureKind,
    ) -> Self {
        Self::Stream {
            msg: msg.into(),
            partial: partial.into(),
            kind,
        }
    }

    /// 服务商返回非 2xx：带上结构化的状态码和分类。
    pub fn http_status(
        status: u16,
        retry_after_ms: Option<u64>,
        body: impl Into<String>,
        message: impl Into<String>,
        kind: FailureKind,
    ) -> Self {
        Self::HttpStatus {
            status,
            retry_after_ms,
            body: body.into(),
            message: message.into(),
            kind,
        }
    }

    /// 这次失败属于哪一类。非 HTTP 失败一律算 [`FailureKind::Other`]。
    pub fn failure_kind(&self) -> FailureKind {
        match self {
            Self::HttpStatus { kind, .. } | Self::Stream { kind, .. } => *kind,
            _ => FailureKind::Other,
        }
    }

    /// 服务商返回的状态码（只有 [`KivaiError::HttpStatus`] 有）。
    ///
    /// [`crate::provider::shape`] 用它判断握手阶段是不是 400/422，命令层测试
    /// 也读它。
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// 服务商返回的原始响应体（只有 [`KivaiError::HttpStatus`] 有）。
    ///
    /// 给「学过的不支持」这类需要看细节的判据用；平时不要拿它当用户文案。
    ///
    /// 形状判定（[`crate::provider::shape`]）拿它和服务商原话做匹配，
    /// 重试仍失败时也用它附上第一次的说明。
    pub fn body(&self) -> Option<&str> {
        match self {
            Self::HttpStatus { body, .. } => Some(body),
            _ => None,
        }
    }
}

/// 构造一个「给用户看」的错误
pub fn fail<T>(msg: impl Into<String>) -> Result<T> {
    Err(KivaiError::Msg(msg.into()))
}

/// 把 reqwest 的错误翻译成人话。
///
/// 这一步很值得：`reqwest` 原始错误长这样
/// `error sending request for url (http://127.0.0.1:11434/api/tags)`，
/// 对新用户来说完全看不出该干什么。
pub fn describe_http(e: &reqwest::Error, what: &str, url: &str) -> String {
    if e.is_timeout() {
        format!("连接 {url} 超时。{what}")
    } else if e.is_connect() {
        format!("连不上 {url}。{what}")
    } else if let Some(status) = e.status() {
        match status.as_u16() {
            401 | 403 => format!("{url} 拒绝了这次请求（HTTP {status}），多半是 API Key 不对。"),
            404 => format!("{url} 上找不到这个接口（HTTP 404），检查地址是否写全。"),
            429 => format!("{url} 说请求太频繁（HTTP 429），等一会儿再试。"),
            _ => format!("{url} 返回了 HTTP {status}。"),
        }
    } else {
        format!("访问 {url} 失败：{e}")
    }
}
