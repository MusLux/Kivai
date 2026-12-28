//! MCP（Model Context Protocol）客户端：把外部服务器的工具接进同一套 agent 循环。
//!
//! ## 门禁在哪一层
//!
//! MCP 和本地工具是**并列**的两条路，不是「MCP 走工作目录那一层」。顺序是：
//!
//! 1. 深度AI 总开关关着 → 配置**根本不读**、进程**根本不启**，本地工具和 MCP
//!    一起没有。
//! 2. 深度AI 开着 → 远端服务器来自 `mcp.json` 的 `mcpServers` 里 **`enabled`
//!    不为 false** 的行；本地服务器来自**开关打开且通过首次启动确认**的 MCP 插件
//!    （清单 `mcp` 块，见 [`crate::deep::extension::runtime::mcp_servers`]）。
//!    `mcp.connect` 能力已废弃，不再参与判据。没有另外的总开关：用不用只看每台
//!    服务器自己的开关。工作目录设没设和 MCP 无关：没有工作目录时 MCP 工具照样能用
//!    （本地工具则一个都没有）。
//! 3. 每一次调用 → 都过 [`crate::deep::policy::confirm`]。MCP 工具默认**第一次问**；
//!    用户点「本轮都允许这个工具」只放行这一轮，点「总是允许这个工具」则把规则写进
//!    `mcp.json` 的 `permissions.allow`，以后不再问（见 [`config::remember_allow`]）。
//!
//! 第 1 条的判据在 [`crate::deep::enabled`]，第 2 条的远端行在 [`config::load_all`]、
//! 本地插件在 [`crate::deep::extension::runtime`]。别在提示词里补。
//!
//! ## 这一版只做 Tools + Prompts
//!
//! Tools 接进 agent 循环；Prompts 只做「用户从输入框主动挑一条，取回文本填进
//! 输入框」——不自动发送，也不新增确认框。Resources / Sampling / Roots 仍然不做：
//! 它们各自要有自己的界面和门禁，不是多解析一段 JSON 就能顺带做完的。
//!
//! ## 配置是 `mcp.json`，界面是它的编辑器
//!
//! **远端**服务器配在数据目录的 `mcp.json` 里（沿用通用的 `mcpServers` 形状，
//! 见 [`config`]）；**本地**服务器由插件清单的 `mcp` 块声明，`mcp.json` 的
//! `localServers` 只存用户覆盖的 env 值。声明了 `mcp.manage` 能力的工具窗口
//! （[`manage`]，内置包 `kivai_mcp_config` 就是一个）可以增删改远端服务器及每台的
//! 开关、填本地插件的 env、测试连接、撤销放行，写回的还是这一份文件；手改文件
//! 也照样有效，任何一方都是下一次读取时生效。
//!
//! 不读项目里的 `.mcp.json`：那个文件跟着仓库走，谁改了仓库谁就改了 Kivai 会启动
//! 什么——配置只能来自用户自己数据目录里那一份。
//!
//! ## 生命周期
//!
//! 一个对话轮次开始时连、结束时关（[`pool`] 顶上有那段取舍）。不是常驻：常驻要处理
//! 配置变更、某台服务器被关掉、进程孤儿三件事，而这一版先把「能用」做扎实。
//!
//! ## 模块
//!
//! - [`config`] 读 `mcp.json`、展开 `${VAR}`、持久放行规则
//! - [`servers`] 把远端配置和本地插件服务器合到一张列表（不连接）
//! - [`protocol`] JSON-RPC 2.0 那一层：请求/响应配对、tools/prompts 的解析
//! - [`transport`] 传输的公共接口（timeout 和错误措辞在这一层统一）
//! - [`stdio`] stdio：长驻子进程、newline-delimited、stderr 排干、杀进程树
//! - [`http`] Streamable HTTP：POST + SSE、`Mcp-Session-Id`
//! - [`client`] 一个服务器：initialize → initialized → tools/list / prompts/list
//! - [`tool`] 把 MCP 工具包成 [`crate::deep::tools::Tool`]，接进门禁
//! - [`pool`] 一轮里所有服务器：并行连、单个失败不连累别人、结束时一起关
//! - [`manage`] 「开元工具」窗口的后端：远端行增删改及每台的启停、本地插件的 env/测试、撤销放行
//! - [`prompt`] 主窗口的提示词读取命令：列提示词、取一条填进输入框

pub mod client;
pub mod config;
pub mod http;
pub mod manage;
pub mod pool;
pub mod prompt;
pub mod protocol;
pub mod servers;
pub mod stdio;
pub mod tool;
pub mod transport;
