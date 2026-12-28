//! 深度AI 的本机工具实现（文件 / 启动 / 命令 / 终端 / Windows UI）。
//!
//! 工具**抽象**（`Tool`、`ToolCtx`、`Risk`、`limits`、参数解析）已经搬到
//! [`crate::tools`]：它不属于深度AI，基础对话的联网工具也要用同一套。
//! 这里只留「这些工具具体怎么做」——路径白名单、确认闸门、工作目录仍然是深度AI
//! 这一层的事。
//!
//! 本地工具文件继续 `use super::{Tool, ToolCtx, arg_str}`：下面那几行 re-export
//! 让它们的写法保持不变，也保证整个工程只有一份 trait 定义。

pub mod audio;
pub mod browser;
pub mod command_tasks;
pub mod extension_doc;
pub(crate) mod fs_common;
pub mod fs_edit;
pub mod fs_grep;
pub mod fs_list;
pub mod fs_read;
pub mod fs_search;
pub mod fs_write;
pub mod image;
pub mod launcher;
pub mod load;
pub mod memory;
pub mod opener;
pub mod output;
pub mod page;
pub mod plan;
pub mod relay;
pub mod run_command;
pub mod shell;
pub mod shell_backend;
pub mod skill;
pub mod ui;

pub use crate::tools::{
    ConfirmationPolicy, Risk, Tool, ToolCtx, ToolFailure, ToolLimits, arg_str,
    arg_str_opt, arg_text, arg_usize_opt, human_size, limits,
};
