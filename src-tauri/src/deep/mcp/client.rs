//! 一台 MCP 服务器：连上、列工具、调工具、列提示词、取提示词、断开。
//!
//! 这个文件只讲 MCP 的语义，不关心底下是 stdio 还是 HTTP——那是
//! [`super::transport`] 的事。

use super::config::McpServerConfig;
use super::http::HttpTransport;
use super::protocol::{self, PromptDef, ServerCapabilities, ToolDef, MAX_PAGES, MAX_PROMPTS, MAX_TOOLS};
use super::stdio::StdioTransport;
use super::transport::Transport;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 连上之后最多等多久让 `initialize` 回来。
///
/// 比普通请求短得多：连不上通常不是「慢」，而是命令打错了、包没装、端口没开。
/// 让用户对着一个转圈的界面等两分钟，不如二十秒就告诉他哪儿不对。
const INIT_TIMEOUT: Duration = Duration::from_secs(20);

pub struct McpClient {
    /// 内部身份（线上名用它；本地插件是 `plugin_<包 id>`）。
    pub server: String,
    /// 给人看的名字（插件清单里的 `name`）。
    pub display: String,
    transport: Arc<dyn Transport>,
    capabilities: ServerCapabilities,
    tools: RwLock<Vec<ToolDef>>,
}

impl McpClient {
    pub async fn connect(
        cfg: &McpServerConfig,
        http: &reqwest::Client,
        cancel: &CancellationToken,
    ) -> std::result::Result<Self, String> {
        Self::connect_with(cfg, http, cancel, false).await
    }

    /// `quiet` 只影响 stdio 的 stderr 是否写进后端日志。「测试连接」用安静模式。
    pub async fn connect_with(
        cfg: &McpServerConfig,
        http: &reqwest::Client,
        cancel: &CancellationToken,
        quiet: bool,
    ) -> std::result::Result<Self, String> {
        Self::open(cfg, http, cancel, quiet, true).await
    }

    /// 只做提示词的连接：握手完成后**不列工具**。
    ///
    /// 有些服务器只提供 prompts，或者 `tools/list` 会报错；正常工具链路仍然强制
    /// 列工具（`connect_with`），这里不给它开后门。
    pub async fn connect_for_prompts(
        cfg: &McpServerConfig,
        http: &reqwest::Client,
        cancel: &CancellationToken,
    ) -> std::result::Result<Self, String> {
        Self::open(cfg, http, cancel, false, false).await
    }

    async fn open(
        cfg: &McpServerConfig,
        http: &reqwest::Client,
        cancel: &CancellationToken,
        quiet: bool,
        load_tools: bool,
    ) -> std::result::Result<Self, String> {
        let shown = cfg.shown_name();
        let transport: Arc<dyn Transport> = match cfg.transport {
            super::config::Transport::Stdio => {
                let command = cfg
                    .command
                    .as_deref()
                    .ok_or_else(|| format!("服务器「{shown}」没有启动命令。"))?;
                Arc::new(
                    StdioTransport::connect_with(
                        command,
                        &cfg.args,
                        &cfg.env,
                        cfg.cwd.as_deref(),
                        quiet,
                    )
                    .await
                    .map_err(|e| format!("服务器「{shown}」起不来：{e}"))?,
                )
            }
            super::config::Transport::Http => {
                let url = cfg
                    .url
                    .as_deref()
                    .ok_or_else(|| format!("服务器「{shown}」没有地址。"))?;
                Arc::new(
                    HttpTransport::new(http.clone(), url, &cfg.headers)
                        .map_err(|e| format!("服务器「{shown}」的地址/请求头有问题：{e}"))?,
                )
            }
        };

        let init = tokio::time::timeout(
            INIT_TIMEOUT,
            transport.request("initialize", protocol::initialize_params(), cancel),
        )
        .await
        .map_err(|_| {
            format!(
                "服务器「{shown}」连上了，但 {} 秒内没有完成 MCP 初始化（initialize）。",
                INIT_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("服务器「{shown}」初始化失败：{e}"))?;

        // 服务器会回它支持的协议版本和能力。不声明 prompts 的服务器不会被提示词
        // 列表当作候选；工具那一侧仍然以 `tools/list` 的实际结果为准。
        let capabilities = protocol::parse_capabilities(&init);

        transport
            .notify("notifications/initialized", json!({}))
            .await
            .map_err(|e| format!("服务器「{}」初始化收尾失败：{e}", cfg.name))?;

        let client = Self {
            server: cfg.name.clone(),
            display: shown.to_string(),
            transport,
            capabilities,
            tools: RwLock::new(Vec::new()),
        };
        if !load_tools {
            return Ok(client);
        }
        let tools = client
            .list_tools(cancel)
            .await
            .map_err(|e| format!("服务器「{shown}」列工具失败：{e}"))?;
        if let Ok(mut guard) = client.tools.write() {
            *guard = tools;
        }
        Ok(client)
    }

    async fn list_tools(
        &self,
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<ToolDef>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.transport.request("tools/list", params, cancel).await?;
            let (mut page, next) = protocol::parse_tool_list(&result)?;
            out.append(&mut page);
            if out.len() >= MAX_TOOLS || next.is_none() {
                break;
            }
            cursor = next;
        }
        if out.len() > MAX_TOOLS {
            out.truncate(MAX_TOOLS);
        }
        Ok(out)
    }

    pub fn tools(&self) -> Vec<ToolDef> {
        self.tools
            .read()
            .map(|t| t.clone())
            .unwrap_or_default()
    }

    /// 服务器有没有在 `initialize` 里声明 `prompts` 能力。
    pub fn prompts_supported(&self) -> bool {
        self.capabilities.prompts
    }

    /// 列这台服务器的提示词。没声明 `capabilities.prompts` 时返回空，不报错。
    pub async fn list_prompts(
        &self,
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<PromptDef>, String> {
        if !self.capabilities.prompts {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self
                .transport
                .request("prompts/list", params, cancel)
                .await?;
            let (mut page, next) = protocol::parse_prompt_list(&result)?;
            out.append(&mut page);
            if out.len() >= MAX_PROMPTS || next.is_none() {
                break;
            }
            cursor = next;
        }
        out.truncate(MAX_PROMPTS);
        Ok(out)
    }

    /// 取一条提示词，返回可以直接填进输入框的文本。
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        if !self.capabilities.prompts {
            return Err(format!("服务器「{}」没有声明提示词（prompts）能力。", self.display));
        }
        let result = self
            .transport
            .request(
                "prompts/get",
                json!({ "name": name, "arguments": arguments }),
                cancel,
            )
            .await?;
        let messages = protocol::parse_prompt_get(&result)?;
        Ok(protocol::prompt_text(&messages))
    }

    /// 调一个工具。`name` 是**服务器认识的那个原名**，不是改写后的线上名。
    pub async fn call(
        &self,
        name: &str,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, String> {
        let result = self
            .transport
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
                cancel,
            )
            .await?;
        protocol::call_result_text(&result)
    }

    pub async fn close(&self) {
        self.transport.close().await;
    }
}
