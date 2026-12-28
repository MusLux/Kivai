//! 把一台 MCP 服务器的工具包装成 Kivai 的 [`Tool`]。
//!
//! ## 默认每条调用都要问，但可以按工具、按轮或跨轮放行
//!
//! MCP 工具是**别人写的程序**：它能访问什么、会不会写盘、会不会发网络请求，
//! Kivai 一概不知道，也无法像本地工具那样用工作目录把它圈起来。所以放行的
//! 范围只到**这一个工具**：
//!
//! - [`Ask::grant`]：本轮「都允许这个工具」——一轮里同一个 `mcp__服务器__工具`
//!   只问第一次，换工具照问（2026-10-21 放宽）；
//! - [`Ask::persist`]：跨轮「总是允许这个工具」，规则写进 `mcp.json` 的
//!   `permissions.allow`。
//!
//! 两个都按**单个工具**放行，不是按整台服务器。跨轮那条用户想收回，就在
//! 「扩展 → 工具 → 开元工具 → MCP」的窗口底部点撤销（也可以手改 `permissions.allow`，
//! 见 [`super::config`]）。
//!
//! ## 名字有两套
//!
//! - `wire`：给模型看的（`mcp__服务器__工具`，见 [`super::protocol::wire_name`]）；
//! - `original`：调用时原样发回服务器的。
//!
//! 两套名字只在这里汇合，**绝不从 wire 反推 original**——服务器名字里可以带 `__`，
//! 反推会在某个用户的名字上悄悄拆错。

use super::client::McpClient;
use super::protocol::ToolDef;
use crate::deep::confirm::{Ask, AskKind, AutoScope, GrantKey, RoundGrant};
use crate::deep::policy::ToolFailure;
use crate::deep::tools::{Risk, Tool, ToolCtx};
use crate::domain::ToolSpec;
use serde_json::Value;
use std::sync::Arc;

pub struct McpTool {
    client: Arc<McpClient>,
    /// 给模型看的名字
    wire: String,
    /// 服务器认识的名字
    original: String,
    description: String,
    schema: Value,
    /// 按需加载的组 id：一台服务器一组（`mcp:<服务器名>`）。
    group: String,
}

impl McpTool {
    pub fn new(client: Arc<McpClient>, wire: String, def: ToolDef) -> Self {
        let mut description = format!(
            "[MCP 服务器「{}」的工具「{}」] {}",
            client.display,
            def.name,
            if def.description.trim().is_empty() {
                "（服务器没有给说明）"
            } else {
                def.description.trim()
            }
        );
        description.push_str(
            "\n这是外部 MCP 工具，不受工作目录限制——它能碰到什么由那个服务器决定。\
             调用前会先弹确认框给用户看（用户可以把这一个工具设成以后都不问）。",
        );
        let group = format!("mcp:{}", client.server);
        Self {
            client,
            wire,
            original: def.name,
            description,
            schema: def.schema,
            group,
        }
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.wire
    }

    fn group(&self) -> Option<&str> {
        Some(self.group.as_str())
    }

    fn group_label(&self) -> Option<&str> {
        Some(self.client.display.as_str())
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    /// MCP 工具**不是**本机工具：没有工作目录时它们照样能用（用户定的层级）。
    fn is_local(&self) -> bool {
        false
    }

    /// MCP 工具**一律**要确认。理由见模块文档。
    fn needs_confirmation(&self) -> bool {
        true
    }

    fn risk(&self) -> Risk {
        // 它做的事不是「逐字节能摆给用户看」的那种。按 Execute 标：界面将来要标注
        // 风险时，这一档最不会误导人。真要细分，服务器自己也没有这个信息。
        Risk::Execute
    }

    fn ask(&self, args: &Value, _ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        let pretty = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
        Ok(Ask {
            summary: format!(
                "想用 MCP 服务器「{}」的工具「{}」。\n\
                 这是一台外部服务器，它能看到什么、会不会写东西，Kivai 不知道，\
                 也不受工作目录限制。看清楚了再点。",
                self.client.display, self.original
            ),
            // 对 MCP 这一档，preview 是**会发给服务器的参数**（不是文件内容）。
            // 界面按 `kind` 分开摆，见 `ConfirmDialog`。
            preview: pretty,
            existing: None,
            kind: AskKind::Mcp,
            // 本轮按**这个工具**放行：线上名就是唯一可靠的身份（原始名在不同
            // 服务器之间会重名）。换工具照问。
            grant: Some(RoundGrant {
                key: GrantKey::Scope(self.wire.clone()),
                label: "本轮都允许这个工具",
            }),
            // 「总是允许这个工具」记的是**线上名**：它就是这个工具在
            // `permissions.allow` 里唯一能唯一对上的身份（原始名在不同服务器之间
            // 会重名）。规则是精确匹配，见 `config::is_allowed`。
            persist: Some(self.wire.clone()),
            // MCP 工具调用单独一档：外部服务器的行为 Kivai 管不了，和本地工具
            // 分开授权，不跟着「跑程序」一起放行。
            scope: Some(AutoScope::McpCall),
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        self.client
            .call(&self.original, args, &ctx.cancel)
            .await
            .map_err(|e| {
                ToolFailure::failed(format!(
                    "MCP 服务器「{}」的工具「{}」没调成：{e}",
                    self.client.display, self.original
                ))
            })
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.wire.clone(),
            description: self.description.clone(),
            parameters: self.schema.clone(),
        }
    }
}
