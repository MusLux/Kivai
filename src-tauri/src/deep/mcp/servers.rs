//! 一轮要连的 MCP 服务器：远端来自 `mcp.json`，本地来自已启用的 MCP 插件。
//!
//! 这里只做拼装，不连接。判据仍然是别处那几处：远端看 `mcp.json` 里每台的
//! `enabled`（[`config::load_all`] 已经滤过），插件开关和首次确认在
//! [`crate::deep::extension::runtime`]。`assemble` 只是把两边已经算好的结果合到
//! 一张列表里，不重新解析文件。

use super::config::{self, McpConfig, McpServerConfig};
use crate::deep::extension::discovery::ExtensionPackage;
use crate::deep::extension::runtime;
use crate::error::Result;
use rusqlite::Connection;
use std::collections::HashSet;
use std::sync::Arc;

/// 这一轮要连的全部服务器：远端是文件里已启用的那些，本地是已启用、已确认的插件。
///
/// 单个服务器配错了是一条 `Err`，不影响别的；本地插件已经由 `runtime` 按
/// 「开关打开 + 首次确认」过滤过，这里不重复判断。
pub fn assemble(
    conn: &Connection,
    packages: &[Arc<ExtensionPackage>],
    enabled_plugins: &HashSet<String>,
    mcp_file: &McpConfig,
) -> Result<Vec<std::result::Result<McpServerConfig, String>>> {
    let remote = mcp_file.servers.clone();
    let local = runtime::mcp_servers(conn, packages, enabled_plugins, &mcp_file.local_env)?;
    Ok(config::merge(remote, local))
}
