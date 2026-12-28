//! 一个能启动的应用。
//!
//! 名字由模型给，路径由 Kivai 自己从开始菜单里算出来（见 `deep::launch`）。
//! 放在中立工具层，是因为 [`ToolCtx`](super::ToolCtx) 要把它递给启动工具；
//! 扫描开始菜单、判断哪些能启动仍然属于深度AI 那一层。

use std::path::PathBuf;

/// 一个能启动的应用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// 给模型和用户看的名字（`.lnk` 去掉扩展名）。
    pub name: String,
    /// **真正交给系统的那个绝对路径**：开始菜单里那个 `.lnk`。
    ///
    /// 存的是 `.lnk` 自己而不是它指向的 exe：「指向谁」要解析 `.lnk` 才拿得到，
    /// 而这里要保证的是**「交给系统的那个字符串是我们自己算出来的、不是模型给的」**。
    pub path: PathBuf,
}
