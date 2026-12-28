//! 主窗口的 MCP 提示词：列出来、取一条。**只读，不走 `mcp.manage`**。
//!
//! 提示词不执行任何东西，也不进 agent 循环：用户从输入框「＋ → MCP 提示词」主动
//! 挑一条，取回的文本填进输入框，改完再发。所以这里不新增确认框，也不走
//! `permission` 那一层；门禁是深度AI 开关，服务器再按每台自己的开关过滤（远端看
//! `mcp.json` 的 `enabled`，本地插件仍由 [`crate::deep::extension::runtime`] 按
//! 「已启用 + 首次确认」过滤）。
//!
//! 弹窗打开时只读配置、**不连接**；用户点开某台服务器才去握手、列它的提示词，
//! 列完立刻关。这样打开选择器不会为了列表把所有本地 stdio 服务器都拉起来。

use super::client::McpClient;
use super::config::{self, McpServerConfig};
use super::protocol::PromptDef;
use super::servers;
use crate::deep;
use crate::deep::extension::host;
use crate::error::{KivaiError, Result, fail};
use crate::state::AppState;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Duration;
use tauri::{State, Webview};
use tokio_util::sync::CancellationToken;

/// 列一台服务器的提示词最多等多久（含启动进程和握手）。
const LIST_BUDGET: Duration = Duration::from_secs(60);

/// 取一条提示词最多等多久：20 秒握手 + 120 秒请求，再留一点余量。
const GET_BUDGET: Duration = Duration::from_secs(150);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptArgumentView {
    pub name: String,
    pub description: String,
    pub required: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptServerView {
    /// 内部名，点开服务器时原样传回来。
    pub server: String,
    /// 给人看的名字。
    pub server_display: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptServerListView {
    pub servers: Vec<McpPromptServerView>,
    /// 配置本身有问题的服务器（比如本地插件的 env 写坏了）。
    pub errors: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptItem {
    /// 内部名，取提示词时原样传回来。
    pub server: String,
    /// 给人看的名字。
    pub server_display: String,
    pub name: String,
    pub title: Option<String>,
    pub description: String,
    pub arguments: Vec<McpPromptArgumentView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptListView {
    /// 服务器有没有在 `initialize` 里声明 `prompts` 能力。
    /// 没声明的服务器只回这一位，不算错误，界面可以说清「为什么是空的」。
    pub supported: bool,
    pub prompts: Vec<McpPromptItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptTextView {
    pub text: String,
}

/// 过了深度AI 门禁之后，拼出这台会话能连的服务器（每台自己的开关已经在
/// `load_all`/插件开关里滤过了）。
fn context(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<Vec<std::result::Result<McpServerConfig, String>>> {
    let deep_on = state.with_db(|conn| Ok(deep::enabled(conn)))?;
    if !deep_on {
        return fail("MCP 提示词属于深度AI。先去「设置 → 深度设置」打开深度AI，再试。");
    }

    let mcp_path = config::path(&state.db_path);
    let mcp_file = config::load_all(&mcp_path);

    // 和 MCP 配置窗口的 `host_context` 同一条路：扩展是全局的，看不看得见只由
    // 深度AI 开关决定；工作目录不参与扩展发现。
    let loaded = host::access_and_packages(state, session_id)?;
    state.with_db(|conn| {
        servers::assemble(conn, &loaded.packages, &loaded.enabled_plugins, &mcp_file)
    })
}

fn with_server(display: &str, error: String) -> String {
    if error.contains("服务器「") {
        error
    } else {
        format!("服务器「{display}」：{error}")
    }
}

fn item_from(server: &str, display: &str, prompt: PromptDef) -> McpPromptItem {
    McpPromptItem {
        server: server.to_string(),
        server_display: display.to_string(),
        name: prompt.name,
        title: prompt.title,
        description: prompt.description,
        arguments: prompt
            .arguments
            .into_iter()
            .map(|arg| McpPromptArgumentView {
                name: arg.name,
                description: arg.description,
                required: arg.required,
            })
            .collect(),
    }
}

fn find_server(
    state: &AppState,
    session_id: Option<&str>,
    server: &str,
) -> Result<McpServerConfig> {
    context(state, session_id)?
        .into_iter()
        .find_map(|entry| match entry {
            Ok(cfg) if cfg.name == server => Some(cfg),
            _ => None,
        })
        .ok_or_else(|| {
            KivaiError::Msg(format!(
                "找不到 MCP 服务器「{server}」，可能刚改过配置。关掉这个窗口重开再试。"
            ))
        })
}

/// 列出当前会话配置的 MCP 服务器。**不连接**，所以弹窗可以立刻打开。
#[tauri::command]
pub async fn mcp_prompt_servers(
    state: State<'_, AppState>,
    webview: Webview,
    session_id: Option<String>,
) -> Result<McpPromptServerListView> {
    host::require_main_webview(&webview)?;

    let mut servers = Vec::new();
    let mut errors = Vec::new();
    for entry in context(&state, session_id.as_deref())? {
        match entry {
            Ok(cfg) => servers.push(McpPromptServerView {
                server: cfg.name.clone(),
                server_display: cfg.shown_name().to_string(),
            }),
            Err(e) => errors.push(e),
        }
    }
    Ok(McpPromptServerListView { servers, errors })
}

/// 读一台服务器的提示词：用户点开它时才连接，列完立刻关。
#[tauri::command]
pub async fn mcp_prompts_list(
    state: State<'_, AppState>,
    webview: Webview,
    session_id: Option<String>,
    server: String,
) -> Result<McpPromptListView> {
    host::require_main_webview(&webview)?;

    let cfg = find_server(&state, session_id.as_deref(), &server)?;
    let display = cfg.shown_name().to_string();
    let cancel = CancellationToken::new();

    let outcome = tokio::time::timeout(LIST_BUDGET, async {
        let client = McpClient::connect_for_prompts(&cfg, &state.http, &cancel).await?;
        let supported = client.prompts_supported();
        let listed = if supported {
            client.list_prompts(&cancel).await.map(Some)
        } else {
            Ok(None)
        };
        client.close().await;
        listed
    })
    .await;

    match outcome {
        Ok(Ok(Some(prompts))) => Ok(McpPromptListView {
            supported: true,
            prompts: prompts
                .into_iter()
                .map(|prompt| item_from(&server, &display, prompt))
                .collect(),
        }),
        Ok(Ok(None)) => Ok(McpPromptListView {
            supported: false,
            prompts: Vec::new(),
        }),
        Ok(Err(e)) => fail(with_server(&display, e)),
        Err(_) => fail(format!(
            "服务器「{display}」在 {} 秒内没有返回提示词列表。",
            LIST_BUDGET.as_secs()
        )),
    }
}

/// 取一条提示词，返回可以直接填进输入框的文本。
#[tauri::command]
pub async fn mcp_prompt_get(
    state: State<'_, AppState>,
    webview: Webview,
    session_id: Option<String>,
    server: String,
    name: String,
    arguments: BTreeMap<String, String>,
) -> Result<McpPromptTextView> {
    host::require_main_webview(&webview)?;

    let cfg = find_server(&state, session_id.as_deref(), &server)?;
    let display = cfg.shown_name().to_string();
    let cancel = CancellationToken::new();

    let outcome = tokio::time::timeout(GET_BUDGET, async {
        let client =
            McpClient::connect_for_prompts(&cfg, &state.http, &cancel).await?;
        let got = client.get_prompt(&name, &arguments, &cancel).await;
        client.close().await;
        got
    })
    .await;

    match outcome {
        Ok(Ok(text)) => Ok(McpPromptTextView { text }),
        Ok(Err(e)) => fail(with_server(&display, e)),
        Err(_) => fail(format!(
            "服务器「{display}」在 {} 秒内没有返回提示词。",
            GET_BUDGET.as_secs()
        )),
    }
}
