//! 子 Agent（Supervisor / Multi-Agent）。
//!
//! 主对话里的深度AI 模型就是 Supervisor；子 Agent 是它手里的工具，不是第二个
//! 会思考的调度器。这个模块只负责**定义**（配置）与后续的运行编排：
//!
//! - [`defs`]：全局的子 Agent 定义 + 项目应用（多对多），增删改查；
//! - [`commands`]：给前端的命令，统一走深度AI 开关和项目在建校验；
//! - [`run`]：把一条定义拉起来跑一次，收窄工具与权限、并发排队、交回摘要；
//! - [`background`]：后台跑完之后回灌结果、通知界面、自动续聊（有轮数上限）。
//!
//! 定义本身是全局的，不归属单个项目；能应用到哪些项目由 `subagent_projects`
//! 决定。普通/未分组会话仍然没有这个功能——调用必须发生在某个在建项目里。

pub mod background;
pub mod builtin;
pub mod commands;
pub mod defs;
pub mod run;
pub mod tools;
