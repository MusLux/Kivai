//! 用 Windows Job Object 管住 Kivai 拉起来的进程树。
//!
//! ## 为什么不是 `taskkill /T`
//!
//! `taskkill /T` 顺着**当前的父子关系**往下杀。一旦中间那个父进程先退了，孙子会被
//! 系统重新认爹（通常是 `explorer.exe` 或某个 broker），那一下之后 `taskkill /T`
//! 就再也找不到它。用户踩过这个坑：一个孤儿 `llama-server` 把内存吃满，而且它被
//! 换进了 pagefile，任务管理器按内存排序的头几名里根本看不到。
//!
//! Job Object 记的是**成员关系**，不是父子关系：进程一旦被放进去，它之后生出来的
//! 东西自动是同一个 job 的成员。`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 再补上下半句
//! ——**最后一个 job 句柄关掉时，整个 job 一起结束**。句柄跟着进程走，所以 Kivai
//! 正常退出、被杀、甚至自己崩了，内核都会替我们收掉这一棵树。
//!
//! ## 起进程时的竞态
//!
//! 先 `CreateProcess` 再 `AssignProcessToJobObject` 之间有一个窗口：子进程可能已经
//! 生出了孙子，那个孙子不会被收进来。所以 [`spawn_with_flags`] 用 `CREATE_SUSPENDED`
//! 起进程，**在它执行第一条指令之前**建 job、放进去、再恢复线程。恢复线程要拿到
//! 主线程句柄，而 `std` / `tokio` 的 `Child` 只给 PID，所以这里用 Toolhelp 快照按
//! PID 找出它唯一的那条线程。
//!
//! ## 不套在哪
//!
//! 扩展的 `detach` 模式**故意**不套：用户点的是「让它在自己的窗口里跑」，Kivai 退出
//! 后它本来就该继续活着。套进 job 会把那个语义改掉。
//!
//! ## 和 `taskkill` 的关系
//!
//! Job 是主路，`taskkill /T` 留着当兜底：job 建不出来、放不进去（比如更老的 Windows
//! 不允许嵌套 job）时，至少还有原来那一手。两条都失败时进程会留下，这比「悄悄假装
//! 杀掉了」诚实。

use std::io;
use std::ops::{Deref, DerefMut};

/// 不弹控制台窗口。
pub const NO_WINDOW: u32 = 0x0800_0000;
/// 自己成一个进程组，别和 Kivai 抢 Ctrl+C。
pub const NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, OpenProcess, OpenThread, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        ResumeThread, THREAD_SUSPEND_RESUME,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    /// 兜底只提醒一次，避免每起一个进程就刷一行。
    static JOB_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

    fn warn_job_fallback(err: &io::Error) {
        if !JOB_FALLBACK_WARNED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[process_job] Job Object 不可用（{err}），这次起进程不套 job；\
                 超时/取消仍走 taskkill /T，但 Kivai 自己崩溃时无法保证收走整棵树。"
            );
        }
    }

    /// 一个 Job 句柄。最后一个克隆被丢掉时，`KILL_ON_JOB_CLOSE` 把成员全干掉。
    ///
    /// `handle` 是 `Option`：系统不允许嵌套 job、或者 `CreateJobObject` 失败时，
    /// [`spawn_with_flags`] 会退回到「不套 job」的正常进程，并用 `Job::disabled()`
    /// 占住这个字段。这样 [`JobChild`] 的 API 不用为兜底分叉，`into_parts` 的调用方
    /// 也不用改。
    pub struct Job {
        handle: Option<HANDLE>,
    }

    // HANDLE 是一个裸指针，但这里只做「关闭」这一件事；句柄本身可以跨线程使用。
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Drop for Job {
        fn drop(&mut self) {
            if let Some(handle) = self.handle {
                unsafe {
                    CloseHandle(handle);
                }
            }
        }
    }

    impl Job {
        /// 建一个「句柄关掉就杀光」的 job。
        pub fn create() -> io::Result<Self> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Job {
                handle: Some(handle),
            };

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const std::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// 没有 job 的占位。析构时什么也不做，进程树交给调用方的 `kill_tree` /
        /// `taskkill /T` 兜底。
        fn disabled() -> Self {
            Job { handle: None }
        }

        /// 把一个**已经在跑**的进程放进 job。之后它生的孩子自动属于这个 job。
        ///
        /// 这个入口没有 `CREATE_SUSPENDED` 的保护：调用方在进程起来之后才拿得到 PID
        /// （portable-pty 就是这样）。它只关掉「已经认爹之后被重新认爹」的缺口，
        /// 不关「认领之前已经生出孙子」的窗口——那个窗口只能靠 [`spawn_with_flags`]。
        pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
            let Some(handle) = self.handle else {
                return Err(io::Error::other("这个 Job 是兜底占位，不能放进程进去。"));
            };
            let process = unsafe {
                OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid)
            };
            if process.is_null() {
                return Err(io::Error::last_os_error());
            }
            let ok = unsafe { AssignProcessToJobObject(handle, process) };
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(process);
            }
            if ok == 0 { Err(err) } else { Ok(()) }
        }
    }

    /// 建 job 并把 pid 放进去。terminal 那种「拿不到 suspended 入口」的地方用。
    pub fn attach(pid: u32) -> io::Result<Job> {
        let job = Job::create()?;
        job.assign_pid(pid)?;
        Ok(job)
    }

    /// 恢复一个用 `CREATE_SUSPENDED` 起出来的进程。
    ///
    /// 刚 `CreateProcess` 完、还没恢复的进程只有一条线程；Toolhelp 快照按 PID 找它。
    /// 找不到也不静默：返回错误，调用方会把进程杀掉——起不来比“起来了但不在 job 里”
    /// 安全。
    fn resume_process(pid: u32) -> io::Result<()> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        let mut resume_error: Option<io::Error> = None;
        let mut ok = unsafe { Thread32First(snapshot, &mut entry) };
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = unsafe {
                    OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID)
                };
                if !thread.is_null() {
                    // `ResumeThread` 失败返回 `u32::MAX`；成功返回**之前的挂起计数**
                    // （0 也可能是成功：线程本来就没挂起）。以前只看 OpenThread
                    // 是否成功，失败时会误报「已恢复」，进程一直挂着等超时。
                    let previous = unsafe { ResumeThread(thread) };
                    let resume_err = if previous == u32::MAX {
                        Some(io::Error::last_os_error())
                    } else {
                        None
                    };
                    unsafe {
                        CloseHandle(thread);
                    }
                    if let Some(err) = resume_err {
                        resume_error = Some(err);
                    } else {
                        resumed = true;
                    }
                }
            }
            ok = unsafe { Thread32Next(snapshot, &mut entry) };
        }
        unsafe {
            CloseHandle(snapshot);
        }

        if let Some(err) = resume_error {
            Err(io::Error::new(
                err.kind(),
                format!("进程起来了，但恢复主线程失败：{err}"),
            ))
        } else if resumed {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "进程起来了，但找不到它的主线程，没法恢复；已经把它杀掉。",
            ))
        }
    }

    /// 一个已经放进 job 的 `tokio` 子进程。
    ///
    /// 解引用到 `tokio::process::Child`，所以原来的 `child.stdout.take()` /
    /// `child.wait()` / `child.id()` 全部照旧。job 跟着这个结构一起析构。
    pub struct JobChild {
        child: tokio::process::Child,
        job: Job,
    }

    impl JobChild {
        /// 拆开：后台任务要把 `Child` 交给收尸任务，同时把 job 留在任务表里
        /// （用户点「停止」或者任务被清掉时，关 job 才是真正杀掉整棵树的那一下）。
        pub fn into_parts(self) -> (tokio::process::Child, Job) {
            (self.child, self.job)
        }
    }

    impl Deref for JobChild {
        type Target = tokio::process::Child;

        fn deref(&self) -> &Self::Target {
            &self.child
        }
    }

    impl DerefMut for JobChild {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.child
        }
    }

    /// 用 `CREATE_SUSPENDED` 起进程：建 job → 放进去 → 恢复线程。
    ///
    /// `flags` 是调用方原来要的创建标志（不弹窗、新进程组……）；这里只额外加上
    /// `CREATE_SUSPENDED`。调用方**不要**自己再调 `creation_flags`。
    pub fn spawn_with_flags(
        cmd: &mut tokio::process::Command,
        flags: u32,
    ) -> io::Result<JobChild> {
        // `tokio::process::Command` 自带 `creation_flags`，不用引 `CommandExt`。
        cmd.creation_flags(flags | CREATE_SUSPENDED);

        let mut child = cmd.spawn()?;
        let Some(pid) = child.id() else {
            let _ = child.start_kill();
            return Err(io::Error::other("进程起来了，但拿不到它的 PID。"));
        };

        let job = match Job::create() {
            Ok(job) => match job.assign_pid(pid) {
                Ok(()) => {
                    if let Err(e) = resume_process(pid) {
                        let _ = child.start_kill();
                        return Err(e);
                    }
                    job
                }
                Err(job_err) => {
                    // 系统不允许嵌套 job（或者别的权限问题）：进程还挂着、一条指令
                    // 都还没跑，可以安全地退回「不套 job」的正常进程。之后超时/取消
                    // 由调用方的 `kill_tree` / `taskkill /T` 杀树，代价是 Kivai 自己
                    // 崩掉时无法靠内核随句柄收走整棵树。
                    if let Err(resume_err) = resume_process(pid) {
                        let _ = child.start_kill();
                        return Err(io::Error::new(
                            resume_err.kind(),
                            format!(
                                "进程放不进 Job Object（{job_err}），恢复线程也失败（{resume_err}）。"
                            ),
                        ));
                    }
                    warn_job_fallback(&job_err);
                    Job::disabled()
                }
            },
            Err(job_err) => {
                // `CreateJobObject` 本身失败，同样退回正常 spawn。
                if let Err(resume_err) = resume_process(pid) {
                    let _ = child.start_kill();
                    return Err(io::Error::new(
                        resume_err.kind(),
                        format!(
                            "建不了 Job Object（{job_err}），恢复线程也失败（{resume_err}）。"
                        ),
                    ));
                }
                warn_job_fallback(&job_err);
                Job::disabled()
            }
        };

        Ok(JobChild { child, job })
    }

    /// 不弹窗口、自己成进程组的 job 子进程（跑命令、后台命令、收工检查）。
    pub fn spawn_hidden(cmd: &mut tokio::process::Command) -> io::Result<JobChild> {
        spawn_with_flags(cmd, NO_WINDOW | NEW_PROCESS_GROUP)
    }

    /// 不弹窗口、但不单独分组的 job 子进程（MCP 这类长连接）。
    pub fn spawn_hidden_plain(cmd: &mut tokio::process::Command) -> io::Result<JobChild> {
        spawn_with_flags(cmd, NO_WINDOW)
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    /// 非 Windows 上没有 job：这个项目不在那儿跑，留一个空实现让 `cfg` 两边都成立。
    pub struct Job;

    impl Job {
        pub fn create() -> io::Result<Self> {
            Ok(Job)
        }

        pub fn assign_pid(&self, _pid: u32) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn attach(_pid: u32) -> io::Result<Job> {
        Ok(Job)
    }

    pub struct JobChild {
        child: tokio::process::Child,
    }

    impl JobChild {
        pub fn into_parts(self) -> (tokio::process::Child, Job) {
            (self.child, Job)
        }
    }

    impl Deref for JobChild {
        type Target = tokio::process::Child;

        fn deref(&self) -> &Self::Target {
            &self.child
        }
    }

    impl DerefMut for JobChild {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.child
        }
    }

    pub fn spawn_with_flags(
        cmd: &mut tokio::process::Command,
        _flags: u32,
    ) -> io::Result<JobChild> {
        Ok(JobChild {
            child: cmd.spawn()?,
        })
    }

    pub fn spawn_hidden(cmd: &mut tokio::process::Command) -> io::Result<JobChild> {
        spawn_with_flags(cmd, 0)
    }

    pub fn spawn_hidden_plain(cmd: &mut tokio::process::Command) -> io::Result<JobChild> {
        spawn_with_flags(cmd, 0)
    }
}

pub use imp::{Job, attach, spawn_hidden, spawn_hidden_plain};

#[cfg(test)]
mod tests {
    use super::*;

    /// 起一个会挂一会儿的进程，把它杀掉，确认它真的没了。
    ///
    /// 用 `ping` 当探针：每台 Windows 都有，而且它会老老实实跑下去，不会自己退。
    #[cfg(windows)]
    #[tokio::test]
    async fn closing_the_job_kills_the_process() {
        let system_root = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").expect("Windows 上一定有 SystemRoot"),
        );
        let ping = system_root.join("System32").join("ping.exe");
        let mut cmd = tokio::process::Command::new(ping);
        cmd.args(["-n", "30", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);

        let child = imp::spawn_hidden_plain(&mut cmd).expect("应该能起 ping");
        let pid = child.id().expect("有 pid");
        drop(child);

        assert!(
            wait_until_gone(pid).await,
            "job 关掉之后这个 pid 不该还活着"
        );
    }

    /// Job 真正要补的是**孙子**：父进程自己退了之后，孙子还在 job 里。
    /// 这里让 PowerShell 起一个 `ping` 然后退出，再把 job 关掉——`ping` 必须跟着没。
    #[cfg(windows)]
    #[tokio::test]
    async fn a_grandchild_is_killed_with_the_job() {
        use tokio::io::AsyncReadExt;

        let system_root = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").expect("Windows 上一定有 SystemRoot"),
        );
        let powershell = system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        let mut cmd = tokio::process::Command::new(powershell);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$p = Start-Process ping.exe -ArgumentList '-n','30','127.0.0.1' \
             -WindowStyle Hidden -PassThru; $p.Id",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

        let mut child = imp::spawn_hidden_plain(&mut cmd).expect("应该能起 PowerShell");
        let mut stdout = child.stdout.take().expect("有 stdout");
        let text = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut s = String::new();
            stdout.read_to_string(&mut s).await.expect("读 stdout");
            s
        })
        .await
        .expect("PowerShell 起子进程不该超过 15 秒");
        let grandchild: u32 = text.trim().parse().expect("stdout 里应该是子进程 PID");

        assert!(
            !wait_until_gone_quick(grandchild).await,
            "先确认孙子进程确实还活着，不然这条测试什么也没证明"
        );

        drop(child);

        assert!(
            wait_until_gone(grandchild).await,
            "父进程已经退出，但 job 关掉之后那个孙子也该一起没"
        );
    }

    /// 很快地看一眼 pid 还在不在（最多等 300ms）。
    #[cfg(windows)]
    async fn wait_until_gone_quick(pid: u32) -> bool {
        for _ in 0..3 {
            if wait_until_gone_now(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    /// 等一个 pid 消失。不依赖 `tasklist` 的输出格式：直接开一个带
    /// `SYNCHRONIZE` 的句柄，等它进入 signaled。
    #[cfg(windows)]
    async fn wait_until_gone(pid: u32) -> bool {
        for _ in 0..50 {
            if wait_until_gone_now(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    /// 此刻这个 pid 还在不在。
    #[cfg(windows)]
    fn wait_until_gone_now(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

        // 进程句柄上的 `SYNCHRONIZE`（`Win32_Storage_FileSystem` 里那份是文件用的，
        // 数值相同，这里直接写，免得为一个常量多开一个 feature）。
        const SYNCHRONIZE: u32 = 0x0010_0000;

        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // 已经没这个进程了（或者 PID 已经被复用但打不开），都算没了。
            return true;
        }
        let gone = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
        unsafe {
            CloseHandle(handle);
        }
        gone
    }
}
