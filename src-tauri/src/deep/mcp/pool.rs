//! 这一轮连上的所有 MCP 服务器。
//!
//! ## 一台挂了不连累别人
//!
//! 连服务器是**并行的**，每台的失败各自收进 `report.errors`，然后作为一句说明添在
//! 回复末尾。**绝不**因为一台 MCP 服务器起不来就让整轮对话失败——本地工具
//! 和基础聊天都还在，用户该得到的是「那台连不上，别的照常」，而不是一个错误气泡。
//!
//! ## 每轮一建、每轮一拆
//!
//! 这一版的生命周期是**一条用户消息**：开始生成时连上，整轮工具调用共用，这一轮
//! 结束就全部关掉（`send_message_deep` 收尾那一段）。
//!
//! 为什么不做成常驻：常驻要处理「配置改了怎么失效」「某一台被关掉怎么收尸」
//! 「窗口关了进程还活着」三件事，而它们每一件都是独立的正确性问题。代价是每条
//! 消息都要重新拉起一次 `npx` 这类命令（几秒）；这个代价是明说的，先记在这儿。
//!
//! ## 工具名的分配在这里
//!
//! 因为它需要同时看见「本地工具」和「所有 MCP 工具」，才能保证不重名
//! （见 [`super::protocol::wire_name`]）。`McpTool` 自己只负责拿到的那个名字。

use super::client::McpClient;
use super::config::McpServerConfig;
use super::protocol::wire_name;
use super::tool::McpTool;
use crate::deep::registry;
use crate::deep::tools::Tool;
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// 这一轮 MCP 的状态：**只有连不上的那些**。连上的服务器和工具在 [`McpPool`]
/// 里（`tools()` 交出去的那一份），不在这里再抄一遍。
///
/// 没有秘密：错误文本里只有服务器名和「为什么连不上」。
#[derive(Clone, Debug, Default)]
pub struct McpReport {
    pub errors: Vec<String>,
}

pub struct McpPool {
    clients: Vec<Arc<McpClient>>,
    report: McpReport,
}

impl McpPool {
    /// 并行连。`configs` 里已经带了「单条配置读不出来」的错误（由
    /// `config::load` 从 `mcp.json` 读出来时产生），这里一并照收。
    pub async fn connect(
        configs: Vec<std::result::Result<McpServerConfig, String>>,
        http: &reqwest::Client,
        cancel: &CancellationToken,
    ) -> Self {
        let tasks = configs.into_iter().map(|cfg| async move {
            match cfg {
                Err(e) => Err(e),
                Ok(cfg) => McpClient::connect(&cfg, http, cancel)
                    .await
                    .map(Arc::new),
            }
        });
        let results = futures_util::future::join_all(tasks).await;

        let mut clients = Vec::new();
        let mut report = McpReport::default();
        for r in results {
            match r {
                Ok(client) => clients.push(client),
                Err(e) => report.errors.push(e),
            }
        }

        Self { clients, report }
    }

    pub fn report(&self) -> &McpReport {
        &self.report
    }

    /// 这一轮可以交给模型的 MCP 工具。
    ///
    /// 名字冲突时按 `registry::names()` 先占位——本地工具的名字优先。模型那边
    /// 只认线上名，两边不重名就不会出现「调了这个、跑的是那个」。
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut used: HashSet<String> = registry::names().into_iter().map(String::from).collect();
        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        for client in &self.clients {
            for def in client.tools() {
                let wire = wire_name(&client.server, &def.name, &used);
                used.insert(wire.clone());
                out.push(Arc::new(McpTool::new(client.clone(), wire, def)));
            }
        }
        out
    }

    /// 全部关掉。**每一轮收尾都必须调用**（stdio 子进程不会因为父进程的逻辑结束
    /// 而自己消失）。
    pub async fn shutdown(&self) {
        let closes = self.clients.iter().map(|c| c.close());
        futures_util::future::join_all(closes).await;
    }
}
