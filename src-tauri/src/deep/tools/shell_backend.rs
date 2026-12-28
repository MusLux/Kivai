//! `kivai_shell` 用哪个终端：探测一次，本机定死。
//!
//! ## 顺序
//!
//! 1. `%ProgramFiles%\Git\bin\bash.exe`、`%ProgramFiles(x86)%\Git\bin\bash.exe`
//! 2. PATH 上的 `git.exe` → `git var GIT_SHELL_PATH`（Git 2.47+）→ `<root>\bin\bash.exe`
//! 3. 都没有就退 PowerShell：PATH 上的 `pwsh.exe` → `%ProgramFiles%\PowerShell\7\pwsh.exe`
//!    → PATH 上的 `powershell.exe` → `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`
//!
//! ## 为什么是 `<root>\bin\bash.exe`，不是 `usr\bin\sh.exe`
//!
//! Git for Windows 报告的是 `<root>\usr\bin\sh.exe`，但 `bin\bash.exe` 这个启动器
//! 才会设 `MSYSTEM` 和 PATH；直接跑后者，`ls` 这类工具会找不到。
//!
//! ## 为什么不扫 PATH 上任意 `bash.exe`
//!
//! Windows `System32\bash.exe` 是 WSL 启动器，`-c` 跑不通；Cygwin / MSYS2 也是半
//! 兼容。这里只认 Git for Windows 的 bash，没有就退 PowerShell——不乱认。
//!
//! ## 判据只此一处
//!
//! 工具描述、参数说明、确认框、真正起进程的 argv 都从同一个 [`ShellBackend`] 来；
//! 探测结果用 [`ShellBackend::current`] 缓存一次。测试通过 [`detect_with`] 注入
//! 假的文件系统 / 环境变量 / `git var` 输出，不看本机实际装了什么。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// `git var` 最多等这么久；等不到就当这台机器没有可用的 Git Bash。
const GIT_VAR_TIMEOUT: Duration = Duration::from_secs(3);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellBackend {
    /// Git for Windows 的 `bin\bash.exe`。
    GitBash { exe: PathBuf },
    /// PowerShell 7（`pwsh.exe`）。
    PowerShell7 { exe: PathBuf },
    /// Windows PowerShell 5.1（`powershell.exe`）。
    WindowsPowerShell { exe: PathBuf },
}

impl ShellBackend {
    pub fn exe(&self) -> &Path {
        match self {
            Self::GitBash { exe } | Self::PowerShell7 { exe } | Self::WindowsPowerShell { exe } => {
                exe
            }
        }
    }

    /// 给模型、确认框和出错文案看的名字。
    pub fn label(&self) -> &'static str {
        match self {
            Self::GitBash { .. } => "Git Bash",
            Self::PowerShell7 { .. } => "PowerShell 7",
            Self::WindowsPowerShell { .. } => "Windows PowerShell 5.1",
        }
    }

    /// 起进程的固定 argv。
    ///
    /// bash 只带 `-c`，不读 profile，行为确定。PowerShell 的包装
    /// 由 `shell.rs` 的 `wrapped()` 拼。
    pub fn argv(&self, script: String) -> Vec<String> {
        match self {
            Self::GitBash { .. } => vec!["-c".to_string(), script],
            Self::PowerShell7 { .. } | Self::WindowsPowerShell { .. } => vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-Command".to_string(),
                script,
            ],
        }
    }

    pub fn is_bash(&self) -> bool {
        matches!(self, Self::GitBash { .. })
    }

    /// 探测一次并缓存。拿不到就是错误文案（两条路都找过）。
    pub fn current() -> Result<ShellBackend, String> {
        static DETECTED: OnceLock<Result<ShellBackend, String>> = OnceLock::new();
        DETECTED.get_or_init(|| detect_with(&RealProbe)).clone()
    }
}

/// 探测需要问系统的四件事。真实实现是 [`RealProbe`]；测试注入假的。
trait Probe {
    fn env(&self, key: &str) -> Option<OsString>;
    fn exists_file(&self, path: &Path) -> bool;
    /// 跑 `git var GIT_SHELL_PATH`；起不来、超时、非零退出都返回 `None`。
    fn git_shell_path(&self, git: &Path) -> Option<String>;
}

fn detect_with(probe: &dyn Probe) -> Result<ShellBackend, String> {
    if let Some(exe) = git_bash(probe) {
        return Ok(ShellBackend::GitBash { exe });
    }
    if let Some(backend) = powershell(probe) {
        return Ok(backend);
    }
    Err("找不到可用的终端：没有 Git Bash，也没有 PowerShell（pwsh 或 powershell.exe）。".to_string())
}

/// 1. ProgramFiles 下的默认安装（不启动任何进程）。
/// 2. git 在 PATH 上但装在别处：问 git 自己（2.47+ 有 `GIT_SHELL_PATH`）。
///
/// 旧版 Git + 非默认安装目录问不出来，落到 PowerShell——可接受，不为此扫注册表。
fn git_bash(probe: &dyn Probe) -> Option<PathBuf> {
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = probe.env(key) {
            let candidate = PathBuf::from(pf).join("Git").join("bin").join("bash.exe");
            if probe.exists_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    let git = find_on_path(probe, "git.exe")?;
    let reported = probe.git_shell_path(&git)?;
    // git 可能吐 `/` 也可能吐 `\`；统一成 `\` 再比对后缀。
    let normalized = reported.trim().replace('/', "\\");
    let lower = normalized.to_ascii_lowercase();
    let suffix = "\\usr\\bin\\sh.exe";
    lower.strip_suffix(suffix)?;
    let root = &normalized[..normalized.len() - suffix.len()];
    let bash = PathBuf::from(root).join("bin").join("bash.exe");
    probe.exists_file(&bash).then_some(bash)
}

fn powershell(probe: &dyn Probe) -> Option<ShellBackend> {
    if let Some(exe) = find_on_path(probe, "pwsh.exe") {
        return Some(ShellBackend::PowerShell7 { exe });
    }
    if let Some(pf) = probe.env("ProgramFiles") {
        let candidate = PathBuf::from(pf)
            .join("PowerShell")
            .join("7")
            .join("pwsh.exe");
        if probe.exists_file(&candidate) {
            return Some(ShellBackend::PowerShell7 { exe: candidate });
        }
    }
    if let Some(exe) = find_on_path(probe, "powershell.exe") {
        return Some(ShellBackend::WindowsPowerShell { exe });
    }
    if let Some(root) = probe.env("SystemRoot") {
        let candidate = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if probe.exists_file(&candidate) {
            return Some(ShellBackend::WindowsPowerShell { exe: candidate });
        }
    }
    None
}

/// 只有**绝对路径**的 PATH 项才算数：相对的 PATH 项会去当前目录找同名 exe。
fn find_on_path(probe: &dyn Probe, name: &str) -> Option<PathBuf> {
    let path = probe.env("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| probe.exists_file(candidate))
}

/// 真实系统。所有检查只看「是不是一个存在的文件」，不运行候选程序（`git var` 除外）。
struct RealProbe;

impl Probe for RealProbe {
    fn env(&self, key: &str) -> Option<OsString> {
        std::env::var_os(key).filter(|v| !v.is_empty())
    }

    fn exists_file(&self, path: &Path) -> bool {
        std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
    }

    fn git_shell_path(&self, git: &Path) -> Option<String> {
        use std::io::Read;
        use std::os::windows::process::CommandExt;

        let mut child = Command::new(git)
            .args(["var", "GIT_SHELL_PATH"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok()?;
        let deadline = Instant::now() + GIT_VAR_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        if !status.success() {
            return None;
        }
        let mut out = String::new();
        child.stdout.take()?.read_to_string(&mut out).ok()?;
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    struct FakeProbe {
        env: HashMap<String, String>,
        files: HashSet<String>,
        git_shell_path: Option<String>,
        git_spawned: std::cell::Cell<bool>,
    }

    impl FakeProbe {
        fn new() -> Self {
            Self {
                env: HashMap::new(),
                files: HashSet::new(),
                git_shell_path: None,
                git_spawned: std::cell::Cell::new(false),
            }
        }

        fn env(mut self, key: &str, value: &str) -> Self {
            self.env.insert(key.to_string(), value.to_string());
            self
        }

        fn file(mut self, path: &str) -> Self {
            self.files.insert(path.to_ascii_lowercase());
            self
        }

        fn git_says(mut self, out: Option<&str>) -> Self {
            self.git_shell_path = out.map(str::to_string);
            self
        }
    }

    impl Probe for FakeProbe {
        fn env(&self, key: &str) -> Option<OsString> {
            self.env.get(key).map(OsString::from)
        }

        fn exists_file(&self, path: &Path) -> bool {
            self.files.contains(&path.to_string_lossy().to_ascii_lowercase())
        }

        fn git_shell_path(&self, _git: &Path) -> Option<String> {
            self.git_spawned.set(true);
            self.git_shell_path.clone()
        }
    }

    const PF_BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
    const GIT: &str = r"G:\Tools\Git\cmd\git.exe";
    const GIT_BASH: &str = r"G:\Tools\Git\bin\bash.exe";
    const WSL_BASH: &str = r"C:\Windows\System32\bash.exe";
    const PWSH7: &str = r"C:\Program Files\PowerShell\7\pwsh.exe";
    const PS51: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

    fn base() -> FakeProbe {
        FakeProbe::new()
            .env("ProgramFiles", r"C:\Program Files")
            .env("ProgramFiles(x86)", r"C:\Program Files (x86)")
            .env("SystemRoot", r"C:\Windows")
    }

    #[test]
    fn program_files_git_bash_wins_without_running_git() {
        let probe = base()
            .file(PF_BASH)
            .file(GIT)
            .file(GIT_BASH)
            .file(WSL_BASH)
            .env("PATH", r"G:\Tools\Git\cmd;C:\Windows\System32")
            .git_says(Some(r"G:\Tools\Git\usr\bin\sh.exe"));

        let b = detect_with(&probe).unwrap();
        assert_eq!(
            b,
            ShellBackend::GitBash {
                exe: PathBuf::from(PF_BASH)
            }
        );
        assert!(!probe.git_spawned.get(), "命中 ProgramFiles 就不该起 git");
    }

    #[test]
    fn x86_program_files_is_checked_too() {
        let probe = base()
            .env("ProgramFiles", r"Z:\Nowhere")
            .file(r"C:\Program Files (x86)\Git\bin\bash.exe");
        let b = detect_with(&probe).unwrap();
        assert_eq!(
            b,
            ShellBackend::GitBash {
                exe: PathBuf::from(r"C:\Program Files (x86)\Git\bin\bash.exe")
            }
        );
    }

    /// Git 装在非默认位置：问 git 自己，并且取的是 `root\bin\bash.exe`，
    /// 不是它报告的 `usr\bin\sh.exe`（启动器才会设 MSYSTEM / PATH）。
    #[test]
    fn git_outside_program_files_is_found_through_git_var() {
        let probe = base()
            .env("PATH", r"G:\Tools\Git\cmd;C:\Windows\System32")
            .file(GIT)
            .file(GIT_BASH)
            .file(WSL_BASH)
            .git_says(Some(r"G:\Tools\Git\usr\bin\sh.exe"));

        let b = detect_with(&probe).unwrap();
        assert_eq!(
            b,
            ShellBackend::GitBash {
                exe: PathBuf::from(GIT_BASH)
            }
        );
    }

    /// `git var` 的 `/` 写法也能认。
    #[test]
    fn forward_slashes_from_git_var_are_accepted() {
        let probe = base()
            .env("PATH", r"G:\Tools\Git\cmd")
            .file(GIT)
            .file(GIT_BASH)
            .git_says(Some("G:/Tools/Git/usr/bin/sh.exe\n"));
        assert_eq!(
            detect_with(&probe).unwrap(),
            ShellBackend::GitBash {
                exe: PathBuf::from(GIT_BASH)
            }
        );
    }

    /// 旧版 Git（没有 GIT_SHELL_PATH）、或报的是别的布局：不瞎猜，退 PowerShell。
    #[test]
    fn git_without_git_shell_path_falls_back_to_powershell() {
        for reported in [None, Some(r"G:\Tools\sh.exe"), Some(r"G:\Other\usr\bin\sh.exe")] {
            let probe = base()
                .env("PATH", r"G:\Tools\Git\cmd;C:\Windows\System32")
                .file(GIT)
                .file(WSL_BASH)
                .file(PS51)
                .git_says(reported);
            assert_eq!(
                detect_with(&probe).unwrap(),
                ShellBackend::WindowsPowerShell {
                    exe: PathBuf::from(PS51)
                },
                "{reported:?}"
            );
        }
    }

    /// PATH 上的 `System32\bash.exe`（WSL 启动器）不认：跳过它，落到 PowerShell。
    #[test]
    fn wsl_bash_on_path_is_ignored() {
        let probe = base()
            .env("PATH", r"C:\Windows\System32")
            .file(WSL_BASH)
            .file(PS51);
        let b = detect_with(&probe).unwrap();
        assert!(matches!(b, ShellBackend::WindowsPowerShell { .. }), "{b:?}");
    }

    /// PATH 上只有裸的 `bash.exe`（Cygwin / MSYS2），也退 PowerShell。
    #[test]
    fn generic_bash_on_path_is_not_used() {
        let probe = base()
            .env("PATH", r"C:\msys64\usr\bin")
            .file(r"C:\msys64\usr\bin\bash.exe")
            .file(PS51);
        assert!(matches!(
            detect_with(&probe).unwrap(),
            ShellBackend::WindowsPowerShell { .. }
        ));
    }

    #[test]
    fn powershell_prefers_pwsh7_on_path_then_program_files() {
        let on_path = base()
            .env("PATH", r"E:\Tools")
            .file(r"E:\Tools\pwsh.exe")
            .file(PWSH7)
            .file(PS51);
        assert_eq!(
            detect_with(&on_path).unwrap(),
            ShellBackend::PowerShell7 {
                exe: PathBuf::from(r"E:\Tools\pwsh.exe")
            }
        );

        let in_pf = base().env("PATH", r"E:\Tools").file(PWSH7).file(PS51);
        assert_eq!(
            detect_with(&in_pf).unwrap(),
            ShellBackend::PowerShell7 {
                exe: PathBuf::from(PWSH7)
            }
        );
    }

    #[test]
    fn powershell_51_falls_back_to_system_root() {
        let probe = base().env("PATH", r"E:\Tools").file(PS51);
        assert_eq!(
            detect_with(&probe).unwrap(),
            ShellBackend::WindowsPowerShell {
                exe: PathBuf::from(PS51)
            }
        );
    }

    #[test]
    fn nothing_installed_is_an_error() {
        let probe = base().env("PATH", r"E:\Tools");
        let e = detect_with(&probe).unwrap_err();
        assert!(e.contains("Git Bash") && e.contains("PowerShell"), "{e}");
    }

    /// 相对 PATH 项里的同名 exe 不算数。
    #[test]
    fn relative_path_entries_are_ignored() {
        let probe = FakeProbe::new()
            .env("PATH", r".\bin")
            .file(r".\bin\pwsh.exe")
            .env("SystemRoot", r"C:\Windows")
            .file(PS51);
        assert!(matches!(
            detect_with(&probe).unwrap(),
            ShellBackend::WindowsPowerShell { .. }
        ));
    }

    #[test]
    fn argv_is_fixed_per_shell() {
        let bash = ShellBackend::GitBash {
            exe: PathBuf::from(PF_BASH),
        };
        assert_eq!(
            bash.argv("ls".into()),
            vec!["-c".to_string(), "ls".to_string()]
        );
        let ps = ShellBackend::WindowsPowerShell {
            exe: PathBuf::from(PS51),
        };
        let argv = ps.argv("x".into());
        assert_eq!(argv[0], "-NoLogo");
        assert_eq!(argv[4], "Bypass");
        assert_eq!(argv[5], "-Command");
        assert_eq!(argv[6], "x");
    }
}
