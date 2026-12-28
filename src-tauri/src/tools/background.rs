//! 后台命令的抽象。
//!
//! 它和 [`ToolCtx`](super::ToolCtx) 上的其他通道（`outputs`、`plan`、`images`）
//! 是同一条纪律：工具层不认「后台任务存在哪儿、怎么起进程」，只认这一个 trait。
//! 实现放在深度AI 那一边（`deep::background`），因为那条路才有工作目录和命令
//! 工具；基础联网循环没有它，给 `None` 就行。
//!
//! ## 为什么 `run_command` 不在这个文件里
//!
//! 起进程、解析程序名、确认框那一套仍然在 `kivai_run_command` 里。这里只放
//! 「起来之后，谁来接住它」——两者分开之后，后台任务可以活过一轮对话，而
//! 工具本身仍然是一次调用返回一个结果。

use std::path::PathBuf;
use std::time::Duration;

use super::ToolFailure;

/// 一次要放到后台跑的命令。字段和前台那条命令是同一次解析的产物。
#[derive(Clone, Debug)]
pub struct BackgroundSpec {
    /// 摆给人看的那一条（已经拼好的命令行）。
    pub label: String,
    /// 折过小写的裸程序名。
    pub program: String,
    /// 解析后的绝对路径。
    pub exe: PathBuf,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// 最多跑多久。实现会再按 [`super::limits::BACKGROUND_TIMEOUT_MAX`] 封一次顶。
    pub max_runtime: Duration,
}

/// 任务此刻在哪个状态。
///
/// `Exited` 的退出码在 [`BackgroundSnapshot::exit_code`] 里：`None` 表示它没有
/// 正常退出（被强行结束、或者等的时候句柄坏了）。这个值只给人和模型看，
/// 不参与任何门禁。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundState {
    Running,
    Exited,
    TimedOut,
    Stopped,
    /// 等进程结束时出了错（句柄坏了这类），不一定是命令失败。
    Lost,
}

/// 任务刚起来时的回执。
#[derive(Clone, Debug)]
pub struct BackgroundStarted {
    pub id: String,
    pub pid: Option<u32>,
    pub max_runtime: Duration,
}

/// 一次取结果拿到的快照。
///
/// `stdout` / `stderr` 只包含**上一次取结果之后新出现的那一段**：后台输出可能
/// 很长（开发服务器一跑就是几屏），每次都把全文再发一遍既浪费上下文，也会让
/// 模型看不出「哪一段是新的」。第一次取时游标在 0，所以拿到的是从头到当前
/// （最多到上限）的全部。
#[derive(Clone, Debug)]
pub struct BackgroundSnapshot {
    pub id: String,
    pub label: String,
    pub program: String,
    pub cwd: PathBuf,
    pub state: BackgroundState,
    pub exit_code: Option<i32>,
    pub elapsed: Duration,
    pub stdout: String,
    pub stderr: String,
    /// 这次读之前就已经被丢掉、模型永远看不到的字节数（输出超过保留上限）。
    pub skipped_bytes: u64,
    /// 两条流是怎么解出来的：UTF-8 → GBK/GB18030 兜底 → 两边都解不干净才用 �。
    pub decode: crate::tools::console_text::Decode,
}

/// 后台任务列表里的一行。
#[derive(Clone, Debug)]
pub struct BackgroundInfo {
    pub id: String,
    pub label: String,
    pub state: BackgroundState,
    pub exit_code: Option<i32>,
    pub elapsed: Duration,
}

/// 后台命令的落点。生产实现是 `deep::background::CommandRegistry`。
///
/// 四个方法都可能失败，但失败的原因只有一种：**这次调用本身不成立**（没有这个
/// id、任务数满了、这个环境不支持后台任务）。命令自身的失败（非零退出码）
/// 是一条正常的快照，不是 `Err`——那正是模型要看的东西。
#[async_trait::async_trait]
pub trait BackgroundTasks: Send + Sync {
    async fn start(&self, spec: BackgroundSpec) -> Result<BackgroundStarted, ToolFailure>;

    /// 取**新**输出并推进游标。同一个任务连续调用两次，第二次只会看到两次之间
    /// 新写的东西。
    async fn snapshot(&self, id: &str) -> Result<BackgroundSnapshot, ToolFailure>;

    /// 停掉一个任务（整棵进程树）。已经结束的任务不算失败，回一句现状。
    async fn stop(&self, id: &str) -> Result<String, ToolFailure>;

    /// 全部任务，新的在前。
    fn list(&self) -> Vec<BackgroundInfo>;
}
