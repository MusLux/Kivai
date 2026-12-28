//! 写配置文件（`mcp.json`）之前的守卫错误。
//!
//! 守卫只做一件事：让「写进去之后下一轮还能读出来」成为硬约束，并且挡住
//! `mcp.json` 的 `permissions.allow` 自改。错误分两种，因为模型下一步该做的事不同：
//!
//! - [`GuardError::Denied`]：**不能这么做**（改 `permissions.allow`）。换个说法也
//!   不成，要请用户手动改；
//! - [`GuardError::Bad`]：**这么写读不出来**（JSON 坏了、形状不对、定义不合法）。
//!   按提示改内容再写一次是允许的。
//!
//! 这个区分和 [`crate::deep::policy::ToolFailure`] 的两种失败一一对应。

use crate::deep::policy::ToolFailure;

#[derive(Debug, Clone)]
pub enum GuardError {
    /// 策略拒绝：不是内容写错了，是这件事本身不许工具自己做。
    Denied(String),
    /// 内容不合法：改对了可以重试。
    Bad(String),
}

impl From<GuardError> for ToolFailure {
    fn from(e: GuardError) -> Self {
        match e {
            GuardError::Denied(m) => ToolFailure::denied(m),
            GuardError::Bad(m) => ToolFailure::failed(m),
        }
    }
}
