//! 兼容层：路径白名单类型已经搬到 [`crate::workspace`]。
//!
//! 它仍然只服务深度AI 的本地工具，但 [`ToolCtx`](crate::tools::ToolCtx) 要引用
//! `Workspace`，而工具抽象已经中立化——所以类型本身也放到中立层，避免
//! `crate::tools` 反过来依赖 `crate::deep`。

pub use crate::workspace::{Workspace, display};
pub(crate) use crate::workspace::{describe_io, same_path};
