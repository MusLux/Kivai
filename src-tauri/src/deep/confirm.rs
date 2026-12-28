//! 兼容层：确认闸门的形状和「怎么问」的 trait 已经搬到 [`crate::tools::confirm`]。
//!
//! 深度AI 仍然提供**怎么问**（`FrontendConfirmer` 在 `deep::commands`），但
//! `Ask` / `AskKind` / `Gate` / `Confirmer` 这些通用类型不再归深度AI 所有。
//! 保留这个模块是为了让旧路径（尤其是测试和前端事件文档里的引用）继续可用。

pub use crate::tools::confirm::*;
