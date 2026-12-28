//! 后台命令：起一个进程，让它接着跑，回头再取输出。
//!
//! ## 它和前台 `kivai_run_command` 的关系
//!
//! 解析程序名、argv 不过 shell、工作目录、确认框这一整套**完全是同一份**：
//! `kivai_run_command` 只是多收了一个 `background: true`，然后在
//! [`crate::tools::background::BackgroundTasks`] 这里把已经解析好的
//! `exe + argv + cwd` 交出去。这个文件不重新解析任何模型给的东西。
//!
//! ## 生命周期
//!
//! - 任务**不跟着一轮对话结束**：它住在 [`AppState`](crate::state::AppState) 上，
//!   下一轮、下下轮都还能用 `kivai_command_task` 取结果（`action=output`），也能停掉（`action=stop`）；
//! - 最多跑 [`limits::BACKGROUND_TIMEOUT_MAX`]（30 分钟），到点杀整棵进程树；
//! - Kivai 退出时 [`CommandRegistry::close_all`] 把它们全部杀掉——用户桌面上
//!   不该留一个不知道从哪来的 `node.exe`；
//! - 同时最多 [`limits::BACKGROUND_TASKS_MAX`] 个在跑，记录最多留
//!   [`limits::BACKGROUND_KEEP`] 条（删的只会是已经结束的）。
//!
//! ## 为什么输出只留尾巴
//!
//! 后台任务最典型的形状是开发服务器：启动时刷一屏，之后偶尔一行。保留头尾
//! 各一半的算法会把最新的报错挤掉；这里改成只留最近
//! [`limits::BACKGROUND_OUTPUT_BYTES`]，并且每次取结果只发**上次之后的新内容**
//! ——模型不需要把同一屏日志读第二遍。
//!
//! ## 杀树：Job Object 为主，`taskkill /T` 兜底
//!
//! 起进程时 [`crate::process_job::spawn_hidden`] 把它放进 job；每个任务持有那个
//! job 句柄，用户点停止、任务超时、任务被清掉、或者 Kivai 退出时关掉句柄，整棵
//! 树一起结束。`taskkill /T` 留着应付 job 没建起来的少数情况。

use crate::tools::background::{
    BackgroundInfo, BackgroundSnapshot, BackgroundSpec, BackgroundStarted, BackgroundState,
    BackgroundTasks,
};
use crate::tools::console_text::{self, Decode};
use crate::tools::{ToolFailure, limits};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncRead;

/// 应用里唯一一份后台任务表。克隆它只是克隆一个 `Arc`。
#[derive(Clone, Default)]
pub struct CommandRegistry {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    tasks: Mutex<HashMap<String, Arc<Task>>>,
    next_id: AtomicU64,
}

struct Task {
    id: String,
    label: String,
    program: String,
    cwd: std::path::PathBuf,
    pid: Option<u32>,
    started: Instant,
    max_runtime: Duration,
    state: Mutex<EndState>,
    /// 用户/模型点名停过它。进程退出时据此把结局记成「被停掉」而不是「自己退出」。
    stop_requested: AtomicBool,
    out: Arc<Mutex<Tail>>,
    err: Arc<Mutex<Tail>>,
    out_cursor: Mutex<u64>,
    err_cursor: Mutex<u64>,
    /// 整棵进程树所属的 job。停止/清理/退出时取出来丢掉，`KILL_ON_JOB_CLOSE`
    /// 就会把成员全干掉（包括被重新认爹的孙子）。
    job: Mutex<Option<crate::process_job::Job>>,
}

/// 任务怎么结束的。`Running` 是唯一一种「还没结束」。
#[derive(Clone, Debug)]
enum EndState {
    Running,
    Exited(Option<i32>),
    TimedOut,
    Stopped,
    Lost,
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Kivai 退出时调用。**同步**杀掉所有还在跑的整棵树。
    ///
    /// 退出钩子里没有异步运行时可用（而且也不该为了杀进程再 await 一次）；
    /// 这里直接调 `taskkill`，和 [`super::tools::run_command`] 里那套是同一个
    /// 地址、同一个参数。杀不掉的（已经自己退了）静默忽略。
    pub fn close_all(&self) {
        let tasks = match self.inner.tasks.lock() {
            Ok(t) => t,
            Err(p) => p.into_inner(),
        };
        for task in tasks.values() {
            if !matches!(*state_of(task), EndState::Running) {
                continue;
            }
            task.stop_requested.store(true, Ordering::SeqCst);
            // 先关 job（真正连孙子一起带走的那一下），再拿 taskkill 兜底。
            if let Ok(mut job) = task.job.lock() {
                let _ = job.take();
            }
            if let Some(pid) = task.pid {
                kill_tree_blocking(pid);
            }
        }
    }

    fn prune_locked(&self, tasks: &mut HashMap<String, Arc<Task>>) {
        if tasks.len() < limits::BACKGROUND_KEEP {
            return;
        }
        // 只删已经结束的，从最老开始。正在跑的一条都不能删——删了就没人能停它了。
        let mut done: Vec<(String, Instant)> = tasks
            .iter()
            .filter(|(_, t)| !matches!(*state_of(t), EndState::Running))
            .map(|(id, t)| (id.clone(), t.started))
            .collect();
        done.sort_by_key(|(_, started)| *started);
        for (id, _) in done {
            if tasks.len() < limits::BACKGROUND_KEEP {
                break;
            }
            tasks.remove(&id);
        }
    }
}

#[async_trait::async_trait]
impl BackgroundTasks for CommandRegistry {
    async fn start(&self, spec: BackgroundSpec) -> Result<BackgroundStarted, ToolFailure> {
        let id = format!("bg-{}", self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1);
        let max_runtime = spec
            .max_runtime
            .clamp(Duration::from_secs(1), limits::BACKGROUND_TIMEOUT_MAX);

        {
            let mut tasks = match self.inner.tasks.lock() {
                Ok(t) => t,
                Err(p) => p.into_inner(),
            };
            self.prune_locked(&mut tasks);
            let running = tasks
                .values()
                .filter(|t| matches!(*state_of(t), EndState::Running))
                .count();
            if running >= limits::BACKGROUND_TASKS_MAX {
                return Err(ToolFailure::failed(format!(
                    "现在已经有 {running} 个后台命令在跑，最多同时 {} 个。\
                     先用 kivai_command_task（action=output）看看它们，或者用 action=stop \
                     停掉不需要的，再起新的。",
                    limits::BACKGROUND_TASKS_MAX
                )));
            }
        }

        let mut cmd = tokio::process::Command::new(&spec.exe);
        cmd.args(&spec.argv)
            .current_dir(&spec.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // 兜底：起进程之后任何一条提前返回的路径都会把 Child 丢掉；丢掉时
            // 这个标志至少把直接子进程带走（整棵树由 job / taskkill 负责）。
            .kill_on_drop(true);

        // `spawn_hidden` 负责「不弹窗 / 新进程组 / 放进 job」这一整套。
        let mut spawned = crate::process_job::spawn_hidden(&mut cmd).map_err(|e| {
            ToolFailure::failed(format!(
                "没能把「{}」放到后台跑起来（{}）：{e}",
                spec.program,
                crate::deep::paths::display(&spec.exe)
            ))
        })?;
        let pid = spawned.id();

        let out = Arc::new(Mutex::new(Tail::new(limits::BACKGROUND_OUTPUT_BYTES)));
        let err = Arc::new(Mutex::new(Tail::new(limits::BACKGROUND_OUTPUT_BYTES)));

        let mut drains = Vec::new();
        if let Some(pipe) = spawned.stdout.take() {
            drains.push(tokio::spawn(drain(pipe, Arc::clone(&out))));
        }
        if let Some(pipe) = spawned.stderr.take() {
            drains.push(tokio::spawn(drain(pipe, Arc::clone(&err))));
        }

        // `Child` 交给收尸任务，job 留在任务表里：停止/清理/退出时关的是它。
        let (child, job) = spawned.into_parts();

        let task = Arc::new(Task {
            id: id.clone(),
            label: spec.label.clone(),
            program: spec.program.clone(),
            cwd: spec.cwd.clone(),
            pid,
            started: Instant::now(),
            max_runtime,
            state: Mutex::new(EndState::Running),
            stop_requested: AtomicBool::new(false),
            out,
            err,
            out_cursor: Mutex::new(0),
            err_cursor: Mutex::new(0),
            job: Mutex::new(Some(job)),
        });

        {
            let mut tasks = match self.inner.tasks.lock() {
                Ok(t) => t,
                Err(p) => p.into_inner(),
            };
            tasks.insert(id.clone(), Arc::clone(&task));
        }

        tokio::spawn(supervise(Arc::clone(&task), child, drains));

        Ok(BackgroundStarted {
            id,
            pid,
            max_runtime,
        })
    }

    async fn snapshot(&self, id: &str) -> Result<BackgroundSnapshot, ToolFailure> {
        let task = self.task(id)?;
        let (stdout, out_skipped, out_kind) = read_stream(&task.out, &task.out_cursor);
        let (stderr, err_skipped, err_kind) = read_stream(&task.err, &task.err_cursor);
        let (state, exit_code) = {
            let s = state_of(&task);
            match &*s {
                EndState::Running => (BackgroundState::Running, None),
                EndState::Exited(code) => (BackgroundState::Exited, *code),
                EndState::TimedOut => (BackgroundState::TimedOut, None),
                EndState::Stopped => (BackgroundState::Stopped, None),
                EndState::Lost => (BackgroundState::Lost, None),
            }
        };
        Ok(BackgroundSnapshot {
            id: task.id.clone(),
            label: task.label.clone(),
            program: task.program.clone(),
            cwd: task.cwd.clone(),
            state,
            exit_code,
            elapsed: task.started.elapsed(),
            stdout,
            stderr,
            skipped_bytes: out_skipped + err_skipped,
            decode: out_kind.combine(err_kind),
        })
    }

    async fn stop(&self, id: &str) -> Result<String, ToolFailure> {
        let task = self.task(id)?;
        if !matches!(*state_of(&task), EndState::Running) {
            return Ok(format!(
                "「{}」（{id}）已经结束了，不用再停。",
                task.label
            ));
        }
        task.stop_requested.store(true, Ordering::SeqCst);
        // 关 job 才是连被重新认爹的孙子一起带走的那一下；taskkill 仍然留着兜底。
        if let Ok(mut job) = task.job.lock() {
            let _ = job.take();
        }
        if let Some(pid) = task.pid {
            super::tools::run_command::kill_tree(Some(pid)).await;
        }
        // 等一小会儿让收尸那条任务把状态写掉：不等的话，模型紧接着取结果会
        // 看到「还在跑」，而它刚刚才被告知「已经停了」。
        for _ in 0..40 {
            if !matches!(*state_of(&task), EndState::Running) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(format!(
            "已经把「{}」（{id}，PID {}）整棵进程树停掉了。",
            task.label,
            task.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "未知".into())
        ))
    }

    fn list(&self) -> Vec<BackgroundInfo> {
        let tasks = match self.inner.tasks.lock() {
            Ok(t) => t,
            Err(p) => p.into_inner(),
        };
        let mut out: Vec<BackgroundInfo> = tasks
            .values()
            .map(|t| {
                let (state, exit_code) = match &*state_of(t) {
                    EndState::Running => (BackgroundState::Running, None),
                    EndState::Exited(code) => (BackgroundState::Exited, *code),
                    EndState::TimedOut => (BackgroundState::TimedOut, None),
                    EndState::Stopped => (BackgroundState::Stopped, None),
                    EndState::Lost => (BackgroundState::Lost, None),
                };
                BackgroundInfo {
                    id: t.id.clone(),
                    label: t.label.clone(),
                    state,
                    exit_code,
                    elapsed: t.started.elapsed(),
                }
            })
            .collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        out
    }
}

impl CommandRegistry {
    fn task(&self, id: &str) -> Result<Arc<Task>, ToolFailure> {
        let tasks = match self.inner.tasks.lock() {
            Ok(t) => t,
            Err(p) => p.into_inner(),
        };
        tasks.get(id).cloned().ok_or_else(|| {
            let names: Vec<&str> = tasks.values().map(|t| t.id.as_str()).collect();
            if names.is_empty() {
                ToolFailure::failed(format!(
                    "没有叫「{id}」的后台命令，现在一条都没有。"
                ))
            } else {
                ToolFailure::failed(format!(
                    "没有叫「{id}」的后台命令。现有的是：{}。",
                    names.join("、")
                ))
            }
        })
    }
}

fn state_of(task: &Task) -> std::sync::MutexGuard<'_, EndState> {
    task.state.lock().unwrap_or_else(|p| p.into_inner())
}

/// 等进程结束、按结局记账。**整棵树**的收尸在这一处。
async fn supervise(
    task: Arc<Task>,
    mut child: tokio::process::Child,
    drains: Vec<tokio::task::JoinHandle<()>>,
) {
    let state = tokio::time::timeout(task.max_runtime, child.wait()).await;
    match state {
        Ok(Ok(status)) => {
            let next = if task.stop_requested.load(Ordering::SeqCst) {
                EndState::Stopped
            } else {
                EndState::Exited(status.code())
            };
            *state_of(&task) = next;
        }
        Ok(Err(e)) => {
            eprintln!("[后台] 没能等到「{}」结束：{e}", task.label);
            *state_of(&task) = EndState::Lost;
        }
        Err(_) => {
            // 超时：先杀直接子进程，再顺父子关系杀整棵树。顺序和前台那条一样。
            let _ = child.start_kill();
            super::tools::run_command::kill_tree(task.pid).await;
            let _ = child.wait().await;
            *state_of(&task) = EndState::TimedOut;
        }
    }

    // 等两条管道把已经写出来的字节读完（最多 [`limits::CMD_DRAIN_GRACE`]）：
    // 不等的话，进程刚退、最后一屏报错还没到，模型取到的是一份不完整的日志。
    for handle in drains {
        let _ = tokio::time::timeout(limits::CMD_DRAIN_GRACE, handle).await;
    }

    // 主进程已经结束了，但 job 里可能还挂着它留下的孩子（比如服务退出前没清掉的
    // worker）。任务结束就关 job，别让它们活到 Kivai 退出。
    if let Ok(mut job) = task.job.lock() {
        let _ = job.take();
    }
}

/// 一条流只留尾巴，并记录总共写了多少字节（游标按它算）。
struct Tail {
    buf: VecDeque<u8>,
    cap: usize,
    total: u64,
}

impl Tail {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            cap: cap.max(1),
            total: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len() as u64);
        for &b in chunk {
            if self.buf.len() == self.cap {
                self.buf.pop_front();
            }
            self.buf.push_back(b);
        }
    }

    /// 从 `cursor` 开始读。返回（文本, 读之前就丢掉的字节数，怎么解出来的）。
    fn read_from(&self, cursor: &mut u64) -> (String, u64, Decode) {
        let base = self.total.saturating_sub(self.buf.len() as u64);
        let start = (*cursor).max(base);
        let skipped = start.saturating_sub(*cursor);
        let skip_in_buf = start.saturating_sub(base) as usize;
        let bytes: Vec<u8> = self.buf.iter().skip(skip_in_buf).copied().collect();
        *cursor = self.total;
        let (text, kind) = console_text::decode(&bytes);
        (text, skipped, kind)
    }
}

fn read_stream(
    tail: &Arc<Mutex<Tail>>,
    cursor: &Mutex<u64>,
) -> (String, u64, Decode) {
    let mut c = cursor.lock().unwrap_or_else(|p| p.into_inner());
    let t = tail.lock().unwrap_or_else(|p| p.into_inner());
    t.read_from(&mut c)
}

async fn drain<R>(mut pipe: R, sink: Arc<Mutex<Tail>>)
where
    R: AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut t) = sink.lock() {
                    t.push(&buf[..n]);
                }
            }
        }
    }
}

/// 退出钩子里用的同步 `taskkill /T`。
fn kill_tree_blocking(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new(
            super::tools::run_command::taskkill_exe(),
        );
        cmd.args(["/T", "/F", "/PID"])
            .arg(pid.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn system32() -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").expect("Windows 上一定有 SystemRoot"))
            .join("System32")
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-bg-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn where_spec(dir: &std::path::Path) -> BackgroundSpec {
        BackgroundSpec {
            label: "where kivai-definitely-not-here".into(),
            program: "where".into(),
            exe: system32().join("where.exe"),
            argv: vec!["kivai-definitely-not-here".into()],
            cwd: dir.to_path_buf(),
            max_runtime: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn a_finished_task_keeps_its_output_and_exit_code() {
        let dir = temp_dir("done");
        let reg = CommandRegistry::new();
        let started = reg.start(where_spec(&dir)).await.unwrap();

        // 等它结束（where 查一个不存在的名字，几十毫秒内就退）。
        // 每次取快照都会推进游标，所以要**把每次拿到的攒起来**再断言——
        // 只看最后一份的话，输出可能在前几次轮询里已经被取走了。
        let mut snap = reg.snapshot(&started.id).await.unwrap();
        let mut seen = format!("{}{}", snap.stdout, snap.stderr);
        for _ in 0..100 {
            if snap.state != BackgroundState::Running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            snap = reg.snapshot(&started.id).await.unwrap();
            seen.push_str(&snap.stdout);
            seen.push_str(&snap.stderr);
        }
        assert_eq!(snap.state, BackgroundState::Exited, "{snap:?}");
        assert_eq!(snap.exit_code, Some(1), "where 找不到名字时退 1：{snap:?}");
        // 别断言具体文字：中文 Windows 上 `where.exe` 的输出是 GBK，这里按
        // UTF-8 读会变成替换字符，工具结果里会有专门的提示。只要证明「抓到了」。
        assert!(!seen.is_empty(), "至少要拿到一条流里的内容：{snap:?}");

        // 第二次取结果：游标已经推进，新的这一份必须是空的。
        let again = reg.snapshot(&started.id).await.unwrap();
        assert_eq!(again.stdout, "", "同一段输出不该发第二遍：{again:?}");
        assert_eq!(again.stderr, "", "同一段输出不该发第二遍：{again:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unknown_id_lists_what_exists() {
        let dir = temp_dir("unknown");
        let reg = CommandRegistry::new();
        let started = reg.start(where_spec(&dir)).await.unwrap();
        let e = reg.snapshot("bg-999").await.expect_err("没有这个任务");
        assert!(e.message().contains(&started.id), "要把现有的 id 列出来：{}", e.message());
        let _ = reg.stop(&started.id).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 停掉会连**子树**一起杀：`ping` 之后的标记文件永远不出现。
    #[tokio::test]
    async fn stop_kills_the_whole_tree() {
        let dir = temp_dir("stop");
        let marker = dir.join("marker.txt");
        let reg = CommandRegistry::new();
        let started = reg
            .start(BackgroundSpec {
                label: "sleep then write".into(),
                program: "cmd".into(),
                exe: system32().join("cmd.exe"),
                argv: vec![
                    "/c".into(),
                    format!(
                        "ping -n 6 127.0.0.1 >nul & echo done> \"{}\"",
                        marker.display()
                    ),
                ],
                cwd: dir.clone(),
                max_runtime: Duration::from_secs(30),
            })
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;
        reg.stop(&started.id).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!marker.exists(), "停掉之后那棵子树必须真的没了");
        assert!(
            matches!(
                reg.snapshot(&started.id).await.unwrap().state,
                BackgroundState::Stopped | BackgroundState::Exited
            ),
            "停掉之后状态不该还是 Running"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tail_keeps_the_end_and_reports_what_was_dropped() {
        let mut t = Tail::new(8);
        t.push(b"abcdefghij");
        let mut cursor = 0;
        let (text, skipped, kind) = t.read_from(&mut cursor);
        assert_eq!(text, "cdefghij", "只留最后 8 个字节");
        assert_eq!(skipped, 2, "游标在 0 时，开头的 2 个字节已经被挤掉了");
        assert_eq!(kind, Decode::Utf8);
        assert_eq!(cursor, 10);

        // 读完之后又写了：只返回新的那一段。
        t.push(b"XY");
        let (text, skipped, _) = t.read_from(&mut cursor);
        assert_eq!(text, "XY");
        assert_eq!(skipped, 0);

        // 游标没动、但中间被挤掉了：要说清丢了多少。
        let mut stale = 0;
        t.push(b"0123456789");
        let (text, skipped, _) = t.read_from(&mut stale);
        assert_eq!(text, "23456789");
        assert_eq!(skipped, 14, "从 0 读起时要把中间丢掉的字节数说清");
    }

    /// `where mmdc` 这类中文 Windows 程序写的是 GBK：取回来的应该是中文，
    /// 而不是一串 �（2026-12-05 实测）。
    #[test]
    fn gbk_bytes_from_a_console_are_read_back_as_text() {
        let mut t = Tail::new(64);
        let (bytes, _, _) = encoding_rs::GBK.encode("信息: 找不到");
        t.push(&bytes);
        let mut cursor = 0;
        let (text, _, kind) = t.read_from(&mut cursor);
        assert_eq!(kind, Decode::Gbk);
        assert_eq!(text, "信息: 找不到");
    }

    #[tokio::test]
    async fn the_concurrency_limit_is_enforced() {
        let dir = temp_dir("limit");
        let reg = CommandRegistry::new();
        let mut ids = Vec::new();
        for _ in 0..limits::BACKGROUND_TASKS_MAX {
            let spec = BackgroundSpec {
                label: "ping".into(),
                program: "cmd".into(),
                exe: system32().join("cmd.exe"),
                argv: vec!["/c".into(), "ping -n 20 127.0.0.1 >nul".into()],
                cwd: dir.clone(),
                max_runtime: Duration::from_secs(30),
            };
            ids.push(reg.start(spec).await.unwrap().id);
        }
        let e = reg
            .start(where_spec(&dir))
            .await
            .expect_err("超过上限要拒");
        assert!(e.message().contains("最多同时"), "{}", e.message());

        for id in ids {
            let _ = reg.stop(&id).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
