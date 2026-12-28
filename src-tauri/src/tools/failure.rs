//! 一次工具调用为什么没成。
//!
//! 「被策略拒了」和「执行了但失败」对用户是**完全不同的两件事**：前者是「我不看
//! 那里」，后者是「我看不了」。混成一个「失败」会让用户以为工具坏了，而不是
//! 意识到自己的路径在白名单之外。所以这里用 [`ToolFailure`] 把两者分开，
//! 一路上带到界面上的 `ToolDenied` 事件。
//!
//! 分法是**给模型**用的，所以判据得跟模型的下一步走：`Denied` = 「换个说法、换个
//! 动作都不会成，别试了」，`Failed` = 「真的试了、没成，可以改参数或查别的原因」。

/// 一次工具调用为什么没成。
#[derive(Debug, Clone)]
pub enum ToolFailure {
    /// 策略层面拒了：白名单拦下、用户没允许、或者工具说不清自己要干什么。
    /// **压根没执行过**，所以不是「出错」，是「不允许」。
    Denied(String),
    /// 真的执行了，但没成：文件不存在、参数不是合法 JSON、读出来是二进制…
    Failed(String),
}

impl ToolFailure {
    pub fn message(&self) -> &str {
        match self {
            ToolFailure::Denied(m) | ToolFailure::Failed(m) => m,
        }
    }

    pub fn denied(reason: impl Into<String>) -> Self {
        ToolFailure::Denied(reason.into())
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        ToolFailure::Failed(reason.into())
    }
}

impl std::fmt::Display for ToolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ToolFailure {}
