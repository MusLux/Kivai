//! 终端 —— 宿主自己画、**只让用户亲手敲**的 PowerShell / cmd 窗口。
//!
//! ## 它为什么不是工具
//!
//! 这一层刻意没有任何一点落在模型那一侧：
//!
//! - 它不在 `deep::registry::TOOLS` 里，深度AI 的工具表里根本没有这一项；
//! - 终端包的清单不许写 `actions`（`manifest::parse` 直接拒），所以「模型 → 扩展
//!   动作」这条路也通不到它；
//! - 它没有桥方法（`extension-bridge.ts` 那份名单里没有 terminal），包里的代码
//!   在终端形态下**根本不会被加载**（`resolve_tool_ui` 提前返回，不要求 `ui/`）；
//! - 下面这四个命令只接主窗口（`require_main`）而且是 Kivai 自己的 React 组件发
//!   出来的：模型没有 IPC 通道，也就没法对着它们下命令。
//!
//! 结论：**这个终端能做的事，只有坐在电脑前的人能让它做**。它不是「给模型放宽了
//! 权限的 shell」——那种东西是 `kivai_shell`，它还在原地、还归模型用、还要确认。
//!
//! ## 为什么是宿主画的
//!
//! 终端形态的窗口里没有任何包自己的 HTML：`ui.mode = "terminal"` 的进程打开后，
//! 前端 `ToolViewHost` 画的是 `TerminalView`（xterm.js），后端开的是 ConPTY。
//! 于是「工具拿不到这个接口」不是靠检查拦下来的，而是**结构上没有这条路**：
//! 用户包写 `ui.mode = "terminal"` 会在加载阶段被 `discovery::parse_package` 拒掉，
//! 运行时 `host::require_terminal_host` 还会再查一次 `built_in`。
//!
//! ## 数据形状
//!
//! PTY 输出按**字节**走：`terminal:data` 里是 base64。不做字符串转换的理由是
//! 不用猜编码——ConPTY 那头已经是 UTF-8 字节流，xterm 这头也吃字节；中间任何一次
//! 按「当前代码页」解码都会把中文切碎。输入同理，base64 解出来原样写进 PTY。
//!
//! ## 一个进程一组会话
//!
//! 侧栏里那个「终端」是**一个内嵌进程**，窗口里的多个标签页是多个 PTY 会话。
//! 会话按 `sessionId` 全局索引，但每个都记着自己是哪个进程的：进程关掉时
//! （`close_embedded_process`）连同它的会话一起收掉，不带出孤儿 shell。

use base64::Engine as _;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use tauri::{AppHandle, Emitter, State, Webview};

use crate::deep::extension::host::{self, MAIN_LABEL};
use crate::error::{fail, KivaiError, Result};
use crate::state::AppState;

/// PTY 输出。`data` 是 base64 的原始字节。
pub const DATA_EVENT: &str = "terminal:data";
/// 壳自己退出了（用户敲了 `exit`，或者进程被杀）。
pub const EXIT_EVENT: &str = "terminal:exit";

/// 一个进程最多同时开几个标签页。
///
/// 这不是安全边界（每多开一个只是多一个由用户自己敲的 shell），是防手滑：
/// 下拉菜单点两下、按住回车不放，别让用户在一个窗口里堆出二十个 PowerShell。
const MAX_SESSIONS_PER_PROCESS: usize = 8;

/// 一次从 PTY 读多少。ConPTY 的管道按块给数据，8K 能把常见的一屏一次读完。
const READ_CHUNK: usize = 8192;

const DEFAULT_ROWS: u16 = 30;
const DEFAULT_COLS: u16 = 120;
/// 尺寸上限：前端给什么就信什么的话，一个算错的 `fit()` 能把 ConPTY 撑爆。
const MAX_ROWS: u16 = 400;
const MAX_COLS: u16 = 1000;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 窗口里能选的壳。
///
/// 先只有这两个：Windows 自带的 Windows PowerShell 和 cmd。PowerShell 7（`pwsh`）
/// 不在这版里——它不是每个 Windows 都装的东西，选单里摆一个打不开的项只会让人
/// 以为坏了。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    Powershell,
    Cmd,
}

/// 一个标签页在界面上需要知道的全部东西。
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub process_id: String,
    pub shell: Shell,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DataPayload {
    process_id: String,
    session_id: String,
    /// base64（标准表，带填充）。空的就不发。
    data: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExitPayload {
    process_id: String,
    session_id: String,
    /// 壳的退出码；拿不到就是 `None`（比如我们主动关的）。
    code: Option<i32>,
}

/// 送给写线程的东西。尺寸也走这里，是为了让「写」和「改大小」顺一个队——
/// 各自拿一把锁去操作 PTY 的话，顺序就说不清了。
enum Input {
    Bytes(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

struct Session {
    info: TerminalSessionInfo,
    /// 直接子进程（壳）。留着它才拿得到 pid 和退出码；**杀**不靠它
    /// （`TerminateProcess` 只杀自己，见 [`kill_tree`]）。
    child: Box<dyn Child + Send + Sync>,
    pid: Option<u32>,
    /// 这个壳所在的 Job Object。会话被移除时跟着析构，`KILL_ON_JOB_CLOSE`
    /// 把壳和它拉起来的一串孙子一起收掉。`portable-pty` 只给得到 PID，所以
    /// 这里是起完之后才放进去的（没有 `CREATE_SUSPENDED` 那道保护）。
    ///
    /// 没有「读」它的地方：它的作用是**持有句柄**，析构时由内核收树。
    #[allow(dead_code)]
    job: Option<crate::process_job::Job>,
    /// 送给写线程。会话被移除时这个端跟着被丢掉，写线程随即收工、关掉 PTY。
    input: Sender<Input>,
    /// 开的先后。界面 reload 之后靠它把标签页按原来的顺序摆回来——
    /// `HashMap` 的遍历顺序和 id 的字典序都跟「谁先开的」没关系。
    seq: u64,
}

/// 应用里所有终端会话。放在 `AppState` 里，跨命令、跨会话缓存都在。
///
/// 锁里只做查表/插入/移除，**从不跨 `.await`**，也从不做 I/O——杀进程是拿完 pid
/// 出了锁再做的事。
pub struct TerminalRegistry {
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    next_seq: std::sync::atomic::AtomicU64,
}

impl Default for TerminalRegistry {
    fn default() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            next_seq: std::sync::atomic::AtomicU64::new(1),
        }
    }
}

impl TerminalRegistry {
    fn table(&self) -> Result<MutexGuard<'_, HashMap<String, Session>>> {
        self.sessions
            .lock()
            .map_err(|_| KivaiError::Msg("终端状态被破坏了，请重启 Kivai。".into()))
    }

    /// 开一个新的壳。`cwd` 是它站着的目录（调用方查好传进来，不在这里读库）。
    ///
    /// **权限跟着 Kivai 自己走**：`spawn_command` 走 `CreateProcessW`，子进程用的是
    /// 当前进程的令牌——Kivai 以管理员身份运行时，这里开出来的 shell 天然也是
    /// 管理员；普通方式运行时就是普通用户。终端不会自己去弹 UAC。
    pub fn open(
        &self,
        app: &AppHandle,
        process_id: &str,
        shell: Shell,
        rows: u16,
        cols: u16,
        cwd: Option<&Path>,
    ) -> Result<TerminalSessionInfo> {
        let (rows, cols) = fit_size(rows, cols);
        {
            let table = self.table()?;
            let count = table
                .values()
                .filter(|s| s.info.process_id == process_id)
                .count();
            if count >= MAX_SESSIONS_PER_PROCESS {
                return fail(format!(
                    "一个终端窗口最多同时开 {MAX_SESSIONS_PER_PROCESS} 个标签页，先关掉一个。"
                ));
            }
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| KivaiError::Msg(format!("开不了终端通道：{e}")))?;
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| KivaiError::Msg(format!("读不了终端通道：{e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| KivaiError::Msg(format!("写不了终端通道：{e}")))?;

        // 壳本身是 `CreateProcessW` 拉起来的，参数由 `CommandBuilder` 逐个引号化，
        // 不经过任何 shell 拼串——这里唯一的字符串就是我们自己写死的那几个参数。
        let cmd = command_for(shell, cwd);
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| KivaiError::Msg(format!("{} 起不来：{e}", shell.program())))?;
        // slave 必须放下：它在这个进程里多活一秒，PTY 就多活一秒，
        // 壳退出之后读端也不会收到 EOF。
        drop(pair.slave);

        let pid = child.process_id();
        let job = pid.and_then(|pid| match crate::process_job::attach(pid) {
            Ok(job) => Some(job),
            Err(e) => {
                // 放不进去不是「起不来」：shell 已经在跑了，继续用；关的时候
                // 还有 `taskkill /T` 兜底。
                eprintln!("[终端] 没能把 PID {pid} 放进 job：{e}");
                None
            }
        });
        let session_id = format!("term-{}", crate::db::new_id());
        let seq = self
            .next_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let info = TerminalSessionInfo {
            session_id: session_id.clone(),
            process_id: process_id.to_string(),
            shell,
            rows,
            cols,
        };

        let (tx, rx) = mpsc::channel::<Input>();
        spawn_writer(pair.master, writer, rx);
        spawn_reader(
            app.clone(),
            self.sessions.clone(),
            session_id.clone(),
            process_id.to_string(),
            reader,
        );

        // 登记不进去（表被锁坏了）就把刚拉起来的壳收掉，别留一个没人认领的 shell。
        match self.table() {
            Ok(mut table) => {
                table.insert(
                    session_id.clone(),
                    Session {
                        info: info.clone(),
                        child,
                        pid,
                        job,
                        input: tx,
                        seq,
                    },
                );
            }
            Err(e) => {
                kill_tree(pid);
                return Err(e);
            }
        }
        Ok(info)
    }

    /// 这个进程开着哪些会话。界面刷新之后靠它把标签页恢复回来。
    pub fn list(&self, process_id: &str) -> Vec<TerminalSessionInfo> {
        let Ok(table) = self.sessions.lock() else {
            return Vec::new();
        };
        let mut rows: Vec<(u64, TerminalSessionInfo)> = table
            .values()
            .filter(|s| s.info.process_id == process_id)
            .map(|s| (s.seq, s.info.clone()))
            .collect();
        // 按开的先后摆：HashMap 的遍历顺序每次都不同，标签页会自己跳来跳去。
        rows.sort_by_key(|(seq, _)| *seq);
        rows.into_iter().map(|(_, info)| info).collect()
    }

    /// 用户在终端里敲的字节（base64）。
    pub fn write(&self, process_id: &str, session_id: &str, data: &str) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| KivaiError::Msg("终端输入解码失败。".into()))?;
        let table = self.table()?;
        let session = session_for(&table, process_id, session_id)?;
        // 写线程可能已经收工了（壳刚退）。这时候输入没有去处，安静丢掉就行——
        // 界面上马上会收到 `terminal:exit`。
        let _ = session.input.send(Input::Bytes(bytes));
        Ok(())
    }

    pub fn resize(&self, process_id: &str, session_id: &str, rows: u16, cols: u16) -> Result<()> {
        let (rows, cols) = fit_size(rows, cols);
        let table = self.table()?;
        let session = session_for(&table, process_id, session_id)?;
        let _ = session.input.send(Input::Resize { rows, cols });
        Ok(())
    }

    /// 关掉一个会话，返回它的 pid（调用方负责杀树）。
    ///
    /// 会话先从表里摘掉再杀：摘掉的那一刻写线程收工、PTY 关掉，壳那边先收到 EOF；
    /// `taskkill` 是兜底，防止壳赖着不走或者留一堆孙子进程。
    pub fn take(&self, process_id: &str, session_id: &str) -> Result<Option<u32>> {
        let mut table = self.table()?;
        let Some(session) = table.get(session_id) else {
            return Ok(None);
        };
        if session.info.process_id != process_id {
            return fail("这个终端会话不属于这个进程。");
        }
        let session = table
            .remove(session_id)
            .ok_or_else(|| KivaiError::Msg("这个终端会话已经不在了。".into()))?;
        Ok(Some(session.pid).flatten())
    }

    /// 关掉某个进程的全部会话，返回要杀的 pid。
    pub fn take_process(&self, process_id: &str) -> Vec<u32> {
        let Ok(mut table) = self.sessions.lock() else {
            return Vec::new();
        };
        let ids: Vec<String> = table
            .values()
            .filter(|s| s.info.process_id == process_id)
            .map(|s| s.info.session_id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| table.remove(&id))
            .filter_map(|s| s.pid)
            .collect()
    }

    /// 退出前把所有壳都收掉。同步、不等待：退出路径上没有地方 await，
    /// 而 `taskkill` 进程自己会跑完。
    pub fn close_all(&self) {
        let Ok(mut table) = self.sessions.lock() else {
            return;
        };
        for (_, session) in table.drain() {
            kill_tree(session.pid);
        }
    }
}

fn session_for<'a>(
    table: &'a HashMap<String, Session>,
    process_id: &str,
    session_id: &str,
) -> Result<&'a Session> {
    let session = table
        .get(session_id)
        .ok_or_else(|| KivaiError::Msg("这个终端标签页已经关掉了。".into()))?;
    if session.info.process_id != process_id {
        return fail("这个终端会话不属于这个进程。");
    }
    Ok(session)
}

/// 壳的命令行。
fn command_for(shell: Shell, cwd: Option<&Path>) -> CommandBuilder {
    let mut cmd = match shell {
        Shell::Powershell => {
            let mut cmd = CommandBuilder::new(powershell_exe());
            // `-NoLogo` 去掉启动横幅；`-NoExit` 让命令跑完留在会话里。
            // 那一串是**只设输出编码**：ConPTY 交给我们的字节按当前代码页编，
            // 中文会碎成半个字；设成 UTF-8 之后 xterm 那头直接按 UTF-8 画。
            cmd.args([
                "-NoLogo",
                "-NoExit",
                "-Command",
                "try{$OutputEncoding=[Console]::OutputEncoding=[Text.Encoding]::UTF8}catch{}",
            ]);
            cmd
        }
        Shell::Cmd => {
            let mut cmd = CommandBuilder::new(cmd_exe());
            // 同上，只是 cmd 的写法：换代码页，`>nul` 免得先打一行「Active code page」。
            cmd.args(["/K", "chcp 65001>nul"]);
            cmd
        }
    };
    // 用户设了能用的工作目录就站在那儿；没有（或那个目录已经打不开）才回用户主目录。
    // 这只是**起点**，不是边界：终端本来就允许 `cd` 到任何地方，不存在「只能在
    // 工作目录里」这回事，别把这里写成一次路径检查。
    match cwd.filter(|p| p.is_dir()) {
        Some(dir) => cmd.cwd(dir),
        None => {
            if let Some(home) = home_dir() {
                cmd.cwd(home);
            }
        }
    }
    cmd
}

fn fit_size(rows: u16, cols: u16) -> (u16, u16) {
    let rows = if rows == 0 { DEFAULT_ROWS } else { rows };
    let cols = if cols == 0 { DEFAULT_COLS } else { cols };
    (rows.min(MAX_ROWS), cols.min(MAX_COLS))
}

/// 写线程：所有输入和改尺寸都从一条通道进来，顺序就是用户敲下去的顺序。
///
/// 它同时**持有 master**。会话被摘掉 → 发送端被丢掉 → `recv` 返回 `Err` →
/// 线程结束 → master 被丢掉 → PTY 关上。这是关标签页时让壳收到 EOF 的那条路。
fn spawn_writer(
    master: Box<dyn MasterPty + Send>,
    mut writer: Box<dyn Write + Send>,
    rx: Receiver<Input>,
) {
    let _ = thread::Builder::new()
        .name("kivai-pty-writer".into())
        .spawn(move || {
            while let Ok(msg) = rx.recv() {
                match msg {
                    Input::Bytes(bytes) => {
                        if writer.write_all(&bytes).and_then(|_| writer.flush()).is_err() {
                            break;
                        }
                    }
                    Input::Resize { rows, cols } => {
                        let _ = master.resize(PtySize {
                            rows,
                            cols,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                }
            }
        });
}

/// 读线程：一直读到 EOF，把字节按 base64 发给主窗口。
///
/// 退出时它**自己**把会话从表里摘掉（顺手拿退出码）。这样「用户敲了 `exit`」和
/// 「用户关了标签页」两种收场都只有一条代码路径——表里没有这个 id 了，就说明
/// 已经收过，谁先到都一样。
fn spawn_reader(
    app: AppHandle,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    session_id: String,
    process_id: String,
    mut reader: Box<dyn Read + Send>,
) {
    let _ = thread::Builder::new()
        .name("kivai-pty-reader".into())
        .spawn(move || {
            let mut buf = [0u8; READ_CHUNK];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                        let _ = app.emit_to(
                            MAIN_LABEL,
                            DATA_EVENT,
                            DataPayload {
                                process_id: process_id.clone(),
                                session_id: session_id.clone(),
                                data,
                            },
                        );
                    }
                    // 读被信号打断不是结束，接着读。
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }

            // 锁只覆盖「摘掉」这一下：`try_wait` 和发事件都在锁外。
            let taken = match sessions.lock() {
                Ok(mut table) => table.remove(&session_id),
                Err(_) => None,
            };
            let code = taken
                .and_then(|mut session| session.child.try_wait().ok().flatten())
                .map(|status| status.exit_code() as i32);
            let _ = app.emit_to(
                MAIN_LABEL,
                EXIT_EVENT,
                ExitPayload {
                    process_id,
                    session_id,
                    code,
                },
            );
        });
}

/// 杀掉一整棵进程树。
///
/// 和 `deep::tools::run_command` 里那个是同一个理由：`TerminateProcess` 只杀自己，
/// 而 PowerShell 里 `npm run dev` 拉起来的那一串孙子进程会活下来。用户踩过这个坑
/// （一个孤儿 `llama-server` 把内存吃满）。
///
/// 失败忽略：进程可能已经自己退了，那时 `taskkill` 报「找不到」，是正常结果。
fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    let mut cmd = std::process::Command::new(crate::deep::tools::run_command::taskkill_exe());
    cmd.args(["/T", "/F", "/PID"])
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd.spawn();
}

impl Shell {
    fn program(self) -> &'static str {
        match self {
            Shell::Powershell => "PowerShell",
            Shell::Cmd => "cmd",
        }
    }
}

/// `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`。
///
/// 走绝对路径而不是 PATH：用户机器上常常还装着 PowerShell 7、或者某个工具目录里
/// 有个同名 exe，那种时候「点的是 PowerShell、起来的是别的东西」正是最不该发生的。
fn powershell_exe() -> PathBuf {
    match system_root() {
        Some(root) => root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
        None => PathBuf::from("powershell.exe"),
    }
}

fn cmd_exe() -> PathBuf {
    if let Some(comspec) = std::env::var_os("ComSpec").filter(|v| !v.is_empty()) {
        return PathBuf::from(comspec);
    }
    match system_root() {
        Some(root) => root.join("System32").join("cmd.exe"),
        None => PathBuf::from("cmd.exe"),
    }
}

fn system_root() -> Option<PathBuf> {
    std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 新标签页从哪儿开始（没有可用的项目/工作目录时的兜底）。
///
/// 用户 2026-10-27 定的是「默认站在当前会话的项目目录，没有项目就是工作目录」
/// ——那个目录由 `terminal_open` 按当前会话解析后传进来；这里只在没设过、或者
/// 那个目录现在打不开时回 `%USERPROFILE%`。这不算把深度AI 的边界带进终端：
/// 目录只是起点。
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(system_root)
}

// ─────────────────────────── 命令 ───────────────────────────
//
// 四个命令的准入是同一句话：**主窗口**（`require_main`）+ **一个内置的终端进程**
// （`require_terminal_host`）。少了任何一条，"工具能不能碰终端"就又变成
// 一个要靠别处检查的问题了。

#[tauri::command]
pub async fn terminal_open(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    // 当前对话会话。界面在极端情况下可能还没有选中会话，所以是可选的。
    session_id: Option<String>,
    shell: Shell,
    rows: u16,
    cols: u16,
) -> Result<TerminalSessionInfo> {
    host::require_main_webview(&webview)?;
    host::require_terminal_host(&state, &process_id)?;
    let cwd = start_dir(&state, session_id.as_deref());
    state
        .terminals
        .open(&app, &process_id, shell, rows, cols, cwd.as_deref())
}

/// 新标签页站在哪儿：**项目会话 → 项目目录；未分组会话 → 工作目录**。
///
/// 目录只是起点，不是边界（终端本来就允许 `cd` 到任何地方），所以这里不走门禁
/// 那套「归档/失效就拒绝」：项目读不出来就安静回落到工作目录，工作目录也没有
/// 时交给 `command_for` 回用户主目录。
///
/// 深度AI 关着时**连读都不读**，和 `deep::gate` 的规矩一致：关着的时候
/// 「用户设了哪个目录」也属于深度AI 的内容。
fn start_dir(state: &AppState, session_id: Option<&str>) -> Option<PathBuf> {
    state
        .with_db(|conn| {
            // 项目会话**只认项目目录**，而项目仍属于深度AI：开关关着时不给起点。
            // 这里不能回落到全局目录——那会把终端开进用户没为这个项目选的范围。
            if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty())
                && crate::deep::project::is_under_project(conn, sid)?
            {
                if !crate::deep::enabled(conn) {
                    return Ok(None);
                }
                return Ok(crate::deep::project::dir_for_session(conn, sid)?);
            }
            // 未分组会话：工作目录是基础功能，不看深度AI 的开关。
            Ok(crate::deep::settings::workspace_raw(conn))
        })
        .ok()
        .flatten()
        .map(PathBuf::from)
}

#[tauri::command]
pub async fn terminal_list(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
) -> Result<Vec<TerminalSessionInfo>> {
    host::require_main_webview(&webview)?;
    host::require_terminal_host(&state, &process_id)?;
    Ok(state.terminals.list(&process_id))
}

#[tauri::command]
pub async fn terminal_write(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    session_id: String,
    data: String,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_terminal_host(&state, &process_id)?;
    state.terminals.write(&process_id, &session_id, &data)
}

#[tauri::command]
pub async fn terminal_resize(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    session_id: String,
    rows: u16,
    cols: u16,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_terminal_host(&state, &process_id)?;
    state.terminals.resize(&process_id, &session_id, rows, cols)
}

#[tauri::command]
pub async fn terminal_close(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    session_id: String,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_terminal_host(&state, &process_id)?;
    if let Some(pid) = state.terminals.take(&process_id, &session_id)? {
        kill_tree(Some(pid));
    }
    Ok(())
}

/// 内嵌进程被关掉时，把它名下的壳一起收掉。
///
/// 由 `close_embedded_process` 调。**不是**前端命令：进程没了，界面上的标签页
/// 也跟着没了，再让前端挨个 `terminal_close` 只会多一圈往返，还漏得掉。
pub(crate) fn close_process_terminals(state: &AppState, process_id: &str) {
    for pid in state.terminals.take_process(process_id) {
        kill_tree(Some(pid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 前端传 0 是可能的：xterm 还没量出尺寸、或者 `fit()` 在隐藏的标签页里返回 0。
    /// 0 不能原样交给 ConPTY——那会开出一个高/宽为 0 的窗口，壳画出来的东西全乱。
    #[test]
    fn a_zero_size_falls_back_to_the_default() {
        assert_eq!(fit_size(0, 0), (DEFAULT_ROWS, DEFAULT_COLS));
        assert_eq!(fit_size(0, 200), (DEFAULT_ROWS, 200));
    }

    /// 前端算错的时候不能让 ConPTY 撑爆。
    #[test]
    fn an_absurd_size_is_clamped() {
        assert_eq!(fit_size(u16::MAX, u16::MAX), (MAX_ROWS, MAX_COLS));
    }

    /// 壳的两种写法**必须**就是前端下拉里那两个值。
    #[test]
    fn the_shell_names_match_the_frontend() {
        assert_eq!(serde_json::to_string(&Shell::Powershell).unwrap(), "\"powershell\"");
        assert_eq!(serde_json::to_string(&Shell::Cmd).unwrap(), "\"cmd\"");
        assert!(serde_json::from_str::<Shell>("\"PowerShell\"").is_err());
    }

    /// 会话不属于这个进程时，写/改尺寸/关都必须被拒。
    ///
    /// 这条防的是「进程 A 的组件拿到了进程 B 的 sessionId」——两个内嵌终端并存时
    /// 才有可能，但那时候拦不住的后果是**把别人正在跑的会话关掉**。
    #[test]
    fn another_process_cannot_touch_this_session() {
        let registry = TerminalRegistry::default();
        let info = TerminalSessionInfo {
            session_id: "term-x".into(),
            process_id: "proc-a".into(),
            shell: Shell::Cmd,
            rows: 30,
            cols: 120,
        };
        // 只放一个没有 PTY 的空壳进去：这些方法在 `session_for` 那一步就该被拒，
        // 走不到真正发输入的地方。`_rx` 留在这一层，好让 `proc-a` 那一次真的
        // 走进「发输入」那一步。
        let (tx, _rx) = mpsc::channel();
        registry.sessions.lock().unwrap().insert(
            info.session_id.clone(),
            Session {
                info,
                child: Box::new(FakeChild),
                pid: None,
                job: None,
                input: tx,
                seq: 1,
            },
        );

        assert!(registry.write("proc-b", "term-x", "YQ==").is_err());
        assert!(registry.resize("proc-b", "term-x", 40, 100).is_err());
        assert!(registry.take("proc-b", "term-x").is_err());
        assert!(registry.write("proc-a", "term-x", "YQ==").is_ok());
        assert_eq!(registry.take_process("proc-a").len(), 0, "pid 是 None 就不该有东西可杀");
    }

    /// 一个不存在的会话：写和改尺寸报错，关掉是 no-op（可能已经被读线程摘掉了）。
    #[test]
    fn a_missing_session_is_reported_or_ignored() {
        let registry = TerminalRegistry::default();
        assert!(registry.write("proc-a", "nope", "YQ==").is_err());
        assert!(registry.resize("proc-a", "nope", 30, 120).is_err());
        assert!(registry.take("proc-a", "nope").unwrap().is_none());
    }

    #[derive(Debug)]
    struct FakeChild;

    impl portable_pty::ChildKiller for FakeChild {
        fn kill(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(FakeChild)
        }
    }

    impl Child for FakeChild {
        fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
            Ok(Some(portable_pty::ExitStatus::with_exit_code(0)))
        }
        fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
            Ok(portable_pty::ExitStatus::with_exit_code(0))
        }
        fn process_id(&self) -> Option<u32> {
            None
        }
        #[cfg(windows)]
        fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
            None
        }
    }
}
