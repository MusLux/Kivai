//! `kivai_shell` —— 在终端里跑一条命令：**有 Git Bash 用 bash，没有用 PowerShell**。
//! **默认每次都问。**
//!
//! ## 为什么要有它
//!
//! 结构化工具是主路：看目录、读文件、搜文件、打开、写文件、启动应用、跑 argv
//! 命令（[`super::run_command`]）。但还有一类事它们**故意没做**——删文件、移动/
//! 改名、建目录、装/卸程序、改系统设置、管道和重定向。这些动作要么没有稳定的
//! 结构化原语，要么每加一个就多一门确认框和一套参数校验。
//!
//! 所以这里是**兜底**：一条终端命令，能做上面那些事。代价是它什么都能做，
//! 所以闸门只有一条——**默认每一次调用都问用户**。另有一个有上界的放宽：
//! 确认框上有「本轮都允许这个目录里的终端命令」，同一轮、同一个起始目录的命令
//! 只问第一次；换目录照问，换一轮从头问。没有跨轮放行。
//!
//! ## 用哪个 shell：探测一次，本机定死
//!
//! 见 [`super::shell_backend`]：Git for Windows 的 bash 在就用 bash（模型对它最
//! 熟）；没有就退 PowerShell 7，再退 Windows PowerShell 5.1。**只有一个工具**，
//! 不给模型摆 bash / powershell 两个工具挑——描述里写明本机是哪个、按哪个方言写。
//! 不扫 PATH 上任意 `bash.exe`（WSL 启动器、Cygwin 都半兼容），见那边的模块文档。
//!
//! ## 不做 shell 字符串/关键词分类
//!
//! 曾经讨论过一张「只读命令不用问」的小表（`Get-ChildItem`、`Get-Content`、
//! `winget search`…），最后没做。理由不是懒得写：这一层**判断不了一条命令真正
//! 会做什么**。别名（`gci` / `gc` / `ls`）、函数、`&`、脚本块、变量展开、
//! `Invoke-Expression`、外部程序——随便一样就能让「看起来只读」的那一条去写盘、
//! 联网、或者跑别的程序。判错一格的代价是「不问就动手」，那是不可逆的。
//!
//! 还有一条更根本的：**即使真的只读，它也能读工作目录外面的东西。**「只读」不等于
//! 「不泄露」——`Get-Content C:\Users\x\.ssh\id_rsa` 是只读的。工作目录是数据边界，
//! 自动放行 shell 的读，等于把那个边界绕过去。
//!
//! 将来要加白名单，也只能是一张**代码里写死的精确表**，而且得用户明确点头；
//! 方向必须是 fail-closed（认不出来的一律问）。
//!
//! ## 工作目录只是**起点**，不是边界
//!
//! 默认在用户设的工作目录里起 shell；给了 `cwd` 就在工作目录里的那个子目录
//! 起。但起完之后它**能去任何地方**：`cd C:\`、绝对路径、盘符、网络路径都行。
//! 这不是漏洞，是 shell 的定义——用户点确认的时候，他知道自己放行的是一条终端
//! 命令。所以确认框里必须把这一点写清楚，不能让人以为它还被工作目录圈着。
//!
//! ## 没有持久会话
//!
//! 每次调用都是**一个新的** shell 进程：`$env:`、函数、`cd` 都不跨调用。
//! 要接着上一条的目录，就在这一条里重新 `Set-Location` / `cd`。理由和
//! `run_command` 一样：常驻一个 shell 等于常驻一个「上一轮留下的状态」，而那个
//! 状态不在任何一次确认框里。
//!
//! ## 固定包装
//!
//! - bash：`<bash.exe> -c <command>`，不读 profile。
//! - PowerShell：`-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command <包装后的脚本>`。
//!   包装只做三件事：设 UTF-8 输出、清 `$LASTEXITCODE`、在末尾把退出码带出来。
//!   **确认框里摆的是模型写的那一条命令**，不是这一串包装——用户要判断的是前者。
//!
//! `NEVER_A_PROGRAM` 那张名单管的是 `kivai_run_command`：那边不接受命令宿主。
//! 这里不经过那张名单，因为**它就是**那个宿主，路径是代码自己算出来的绝对路径，
//! 不是模型给的名字。

use super::run_command::{Exec, run_process};
use super::shell_backend::ShellBackend;
use super::{Risk, Tool, ToolCtx, ToolLimits, arg_str_opt, arg_usize_opt, limits};
use crate::deep::confirm::{Ask, AskKind, AutoScope, Gate, GrantKey, RoundGrant};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use serde_json::Value;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

pub struct Shell;

const DESC_BASH: &str = "用 **Git Bash** 执行一条命令（终端兜底）：删/移/改名、建目录、装/卸载软件、管道、重定向、`&&`、带参启动程序。默认**每一次**都弹确认框；点「本轮都允许这个目录里的终端命令」后，本轮同一起始目录免问，换目录照问，没有「总是允许」。cwd 只是起点，不是沙箱（可 `cd` 或绝对路径）；每次调用是新进程，变量/函数不跨调用。默认等 120 秒（timeout_ms 上限 600），超时/中断杀整棵进程树；输出头尾各留 64 KB。直接写 bash 命令正文，别套 `bash -c`。";

const DESC_PS7: &str = "用 **PowerShell 7** 执行一条命令（终端兜底）：删/移/改名、建目录、装/卸载软件、管道、重定向、`&&`、带参启动程序。默认**每一次**都弹确认框；点「本轮都允许这个目录里的终端命令」后，本轮同一起始目录免问，换目录照问，没有「总是允许」。cwd 只是起点，不是沙箱（可 `Set-Location` 或绝对路径）；每次调用是新进程，`cd`/变量/函数不跨调用。默认等 120 秒（timeout_ms 上限 600），超时/中断杀整棵进程树；输出头尾各留 64 KB。直接写脚本正文，别写 `pwsh -Command`。";

const DESC_PS51: &str = "用 **Windows PowerShell 5.1** 执行一条命令（终端兜底）：删/移/改名、建目录、装/卸载软件、管道、重定向、带参启动程序。默认**每一次**都弹确认框；点「本轮都允许这个目录里的终端命令」后，本轮同一起始目录免问，换目录照问，没有「总是允许」。cwd 只是起点，不是沙箱（可 `Set-Location` 或绝对路径）；每次调用是新进程，`cd`/变量/函数不跨调用。默认等 120 秒（timeout_ms 上限 600），超时/中断杀整棵进程树；输出头尾各留 64 KB。按 5.1 语法写（没有 `&&`），直接写脚本正文，别写 `powershell -Command`。";

fn description_for(backend: &ShellBackend) -> &'static str {
    match backend {
        ShellBackend::GitBash { .. } => DESC_BASH,
        ShellBackend::PowerShell7 { .. } => DESC_PS7,
        ShellBackend::WindowsPowerShell { .. } => DESC_PS51,
    }
}

fn command_param_for(backend: &ShellBackend) -> &'static str {
    match backend {
        ShellBackend::GitBash { .. } => {
            "bash 命令正文（不是整个命令行），如 `ls -la`；管道、重定向、`&&` 按 bash 语法。"
        }
        ShellBackend::PowerShell7 { .. } => {
            "PowerShell 7 脚本正文（不是整个命令行），如 `Get-ChildItem -Force`；管道、重定向、`&&` 按 PowerShell 语法。"
        }
        ShellBackend::WindowsPowerShell { .. } => {
            "PowerShell 5.1 脚本正文（不是整个命令行），如 `Get-ChildItem -Force`；没有 `&&`，用 `;` 串命令。"
        }
    }
}

const CWD_PARAM: &str = "从哪个子目录开始（相对或绝对路径）；默认工作目录。只是起点，可再 `cd` 出去。";

impl Shell {
    fn cwd_param() -> &'static str {
        CWD_PARAM
    }

    /// 本机后端；探测失败时说清楚两条路都找过。
    fn backend() -> Result<ShellBackend, ToolFailure> {
        ShellBackend::current().map_err(ToolFailure::failed)
    }

    /// 解析这次调用。`gate()` / `ask()` / `run()` 都走这一处。
    ///
    /// 解析失败全是 `Failed`（不是 `Denied`）：参数太长、命令为空、cwd 不存在，
    /// 都是「改一改就能成」的事；而「没有工作目录」由 `agent::run_tool` 在更外层
    /// 按本地工具统一拒绝。
    fn parse(args: &Value, ctx: &ToolCtx<'_>) -> Result<Exec, ToolFailure> {
        let backend = Self::backend()?;
        Self::parse_with(args, ctx, &backend)
    }

    /// 指定后端的解析（测试用：不依赖本机实际探测到哪一个）。
    fn parse_with(
        args: &Value,
        ctx: &ToolCtx<'_>,
        backend: &ShellBackend,
    ) -> Result<Exec, ToolFailure> {
        // 命令正文**不 trim**：前导/尾随空白一般无害，但它也是用户会看到的那一条
        // 命令的一部分；原样摆出去，框里的和跑的是同一份。
        let command = match args.get("command") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
            Some(Value::String(_)) => {
                return Err(ToolFailure::failed("参数 command 是空的。"));
            }
            Some(other) => {
                return Err(ToolFailure::failed(format!(
                    "参数 command 该是一个字符串，收到的是 {other}。"
                )));
            }
            None => return Err(ToolFailure::failed("缺参数 command。")),
        };

        // 和 `kivai_run_command` 同一条上限：到了 8 KB 就不是「一条命令」了，
        // 多半是模型把一整份文件塞进了命令里——那时候它要的是写文件。
        if command.len() > limits::CMD_ARGS_BYTES {
            return Err(ToolFailure::failed(format!(
                "这条命令有 {}，太长了（上限 {}）。命令不该有这么长——\
                 要写这么多东西的话，用 kivai_write_file 写进一个文件再执行它。",
                super::human_size(command.len() as u64),
                super::human_size(limits::CMD_ARGS_BYTES as u64),
            )));
        }

        let ws = ctx.ws()?;

        // `cwd` 只在**起进程**这一步起作用，而且必须已经在工作目录里——不是安全
        // 边界（起完之后它照样能 `cd` 出去），只是「默认从哪儿开始」。
        // 走 `resolve` 是因为它要一个**已经存在**的目录，正好合身。
        let cwd = match arg_str_opt(args, "cwd") {
            Some(rel) => ws.resolve_scoped(&rel, ctx.mode)?,
            None => ws.root().to_path_buf(),
        };

        let timeout = match arg_usize_opt(args, "timeout_ms") {
            Some(ms) if ms > 0 => Duration::from_millis(ms as u64).min(limits::CMD_TIMEOUT_MAX),
            _ => limits::CMD_TIMEOUT_DEFAULT,
        };

        let exe: PathBuf = backend.exe().to_path_buf();
        let script = if backend.is_bash() {
            command.clone()
        } else {
            wrapped(&command)
        };

        Ok(Exec {
            // 确认框和结果第一行摆的都是**这一条**，不是包装后的那一串。
            label: command,
            program: backend.label().to_string(),
            exe,
            argv: backend.argv(script),
            cwd,
            timeout,
            // shell 和 run_command 共用同一档输出上限；扩展 run 才用另一份。
            output_bytes: crate::deep::tools::limits::CMD_OUTPUT_BYTES,
        })
    }

    /// 摆给用户看的那一份。**有按目录的本轮放行，没有 persist。**
    ///
    /// 放行范围是**起进程的那个目录**：同一个目录里的终端命令这一轮只问一次，
    /// 换目录照问。终端能做任何事，所以放行也只到「这一个目录、这一轮」，
    /// 不是「终端这个工具以后都不问」；跨轮持久放行只给 MCP 工具。
    fn brief_of(exec: &Exec) -> Ask {
        Ask {
            summary: format!(
                "用终端（{}）执行命令：{}\n程序：{}\n工作目录：{}（只是起点，命令可以去别处）",
                exec.program,
                exec.label,
                display(&exec.exe),
                display(&exec.cwd),
            ),
            // 逐字的命令正文。包装是代码写死的，模型改不了，所以用户要判断的
            // 就是这一条。
            preview: exec.label.clone(),
            // 终端没有「旧内容」这回事：它不是覆盖一个文件，是去做一件事。
            existing: None,
            kind: AskKind::Shell,
            grant: Some(RoundGrant {
                // cwd 是 `Workspace::resolve` canonicalize 过的绝对路径，所以
                // 同一个目录跨调用是同一个字符串；它是一个不透明 key，这一层不解释它。
                key: GrantKey::Scope(format!("shell:{}", display(&exec.cwd))),
                label: "本轮都允许这个目录里的终端命令",
            }),
            persist: None,
            // 终端单独一档：它不受任何结构约束，授权框里默认不勾。
            scope: Some(AutoScope::KivaiShell),
        }
    }

    /// 测试用：指定后端真的跑一条。
    #[cfg(test)]
    async fn run_with(
        &self,
        args: &Value,
        ctx: &ToolCtx<'_>,
        backend: &ShellBackend,
    ) -> Result<String, ToolFailure> {
        let exec = Self::parse_with(args, ctx, backend)?;
        run_process(&exec, ctx).await
    }
}

/// 把模型给的命令包进固定脚本：UTF-8 输出 + 清 `$LASTEXITCODE` + 带出退出码。
///
/// 为什么需要末尾那几行：`powershell.exe -Command` 自己的退出码只反映「有没有
/// 终止性错误」，不反映最后一条**原生命令**的退出码。不补的话，`cmd /c exit 7`
/// 这种会显示成 0，模型会以为它成功了。
///
/// 末尾顺序经过 5.1 的兼容修正：先在 `$?` 为真时退 0；`$?` 为假但
/// `$LASTEXITCODE` 是非零整数时带出它；只剩「错误是 NativeCommandError 且
/// `$LASTEXITCODE` 是 0」才放行 0（Windows PowerShell 5.1 把重定向过的原生
/// stderr 变成 ErrorRecord，会让 `cmd /c ... 2>&1` 明明退出 0 却 `$?` 为假）——
/// 这样 `cmd /c exit 0; Get-Item 不存在` 这种「残留的 LASTEXITCODE=0」不会把
/// 后面那条失败的 cmdlet 盖成成功。其余一律 1。
///
/// 命令以反引号结尾时不追加：那会把后缀续进模型最后一条语句里，交给 PowerShell
/// 当解析错误处理（exit 1，什么都不跑）。
fn wrapped(command: &str) -> String {
    let head = "$ErrorActionPreference = 'Continue'\n\
                $global:LASTEXITCODE = $null\n\
                try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }\n";
    if command.trim_end().ends_with('`') {
        return format!("{head}{command}\n");
    }
    const TAIL: &str = "\
$kivaiOk = $?\n\
$kivaiNative = $LASTEXITCODE\n\
if ($kivaiOk) { exit 0 }\n\
if ($kivaiNative -is [int] -and $kivaiNative -ne 0) { exit $kivaiNative }\n\
if ($Error.Count -gt 0 -and \"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\") { exit 0 }\n\
exit 1\n";
    format!("{head}{command}\n{TAIL}")
}

#[async_trait::async_trait]
impl Tool for Shell {
    fn name(&self) -> &'static str {
        "kivai_shell"
    }

    fn description(&self) -> &'static str {
        match ShellBackend::current() {
            Ok(backend) => description_for(&backend),
            // 探测失败时工具调用也会报错；这里给 5.1 那份最保守的说明，不发现实。
            Err(_) => DESC_PS51,
        }
    }

    fn parameters(&self) -> Value {
        let backend = ShellBackend::current().unwrap_or(ShellBackend::WindowsPowerShell {
            exe: PathBuf::new(),
        });
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": command_param_for(&backend),
                },
                "cwd": {
                    "type": "string",
                    "description": Shell::cwd_param(),
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "毫秒；默认 120000，上限 600000。"
                }
            },
            "required": ["command"]
        })
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn risk(&self) -> Risk {
        // 和 `kivai_run_command` 同一档，而且比它更宽：一条被允许的终端命令
        // 能做的事没有上界。
        Risk::Execute
    }

    fn mutates_files(&self) -> bool {
        // 终端能删、能移、能新建。检查点必须在它跑之前留。
        true
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            // 和 `parse` 里那道 8 KB 命令正文检查是同一个数。
            max_input_bytes: Some(limits::CMD_ARGS_BYTES),
            // stdout / stderr 各留一份，所以总产出上限是两倍。
            max_output_bytes: Some(limits::CMD_OUTPUT_BYTES.saturating_mul(2)),
            timeout: Some(limits::CMD_TIMEOUT_DEFAULT),
            max_timeout: Some(limits::CMD_TIMEOUT_MAX),
            ..ToolLimits::default()
        }
    }

    /// **永远 `Ask`。** 这一档没有白名单，也没有任何「看起来只读」的旁路——
    /// 理由见模块文档。
    fn gate(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
        Ok(Gate::Ask(Self::brief_of(&Self::parse(args, ctx)?)))
    }

    /// `gate` 已经把 `Ask` 交出去了；留着是为了守住 trait 那条契约（说了要问的
    /// 工具必须说得出自己干什么）。
    fn ask(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        Ok(Self::brief_of(&Self::parse(args, ctx)?))
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let exec = Self::parse(args, ctx)?;
        run_process(&exec, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-shell-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn workspace() -> (Workspace, TempDir) {
        let dir = TempDir::new("ws");
        let ws = Workspace::new(dir.path()).expect("刚建的临时目录总是个好工作目录");
        (ws, dir)
    }

    fn ctx_of(ws: &Workspace) -> ToolCtx<'_> {
        ToolCtx::reading(ws, CancellationToken::new())
    }

    /// 本机实际探测到的后端（用它做闸门类测试，断言跟着它走）。
    fn host_backend() -> ShellBackend {
        ShellBackend::current().expect("测试机上至少该有 PowerShell")
    }

    /// 固定拿 Windows PowerShell 5.1；没有就跳过（返回 None）。
    fn ps51_backend() -> Option<ShellBackend> {
        let root = std::env::var_os("SystemRoot")?;
        let exe = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        exe.is_file()
            .then_some(ShellBackend::WindowsPowerShell { exe })
    }

    /// 探测结果恰好是 Git Bash 才返回（没有就跳过 bash 实跑测试）。
    fn git_bash_backend() -> Option<ShellBackend> {
        match ShellBackend::current() {
            Ok(b @ ShellBackend::GitBash { .. }) => Some(b),
            _ => None,
        }
    }

    #[test]
    fn all_three_descriptions_are_short_and_keep_the_contracts() {
        for (backend, dialect) in [
            (
                ShellBackend::GitBash {
                    exe: PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
                },
                "bash",
            ),
            (
                ShellBackend::PowerShell7 {
                    exe: PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                },
                "pwsh",
            ),
            (
                ShellBackend::WindowsPowerShell {
                    exe: PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
                },
                "powershell",
            ),
        ] {
            let d = description_for(&backend);
            assert!(d.chars().count() <= 325, "{} 说明太长：{} 字", backend.label(), d.chars().count());
            for needle in [
                backend.label(),
                "每一次",
                "确认",
                "不是沙箱",
                "进程树",
                "120",
                dialect,
            ] {
                assert!(d.contains(needle), "{} 说明里少了「{needle}」：{d}", backend.label());
            }
            assert!(
                d.contains("本轮都允许这个目录里的终端命令") && d.contains("没有「总是允许」"),
                "得写清楚本轮按目录放行、跨轮不给：{d}"
            );
        }
    }

    #[test]
    fn parameter_schemas_stay_within_budget() {
        for backend in [
            ShellBackend::GitBash {
                exe: PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
            },
            ShellBackend::PowerShell7 {
                exe: PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            },
            ShellBackend::WindowsPowerShell {
                exe: PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            },
        ] {
            let params = json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": command_param_for(&backend) },
                    "cwd": { "type": "string", "description": Shell::cwd_param() },
                    "timeout_ms": { "type": "integer", "description": "毫秒；默认 120000，上限 600000。" }
                },
                "required": ["command"]
            });
            let chars = serde_json::to_string(&params).unwrap().chars().count();
            assert!(chars <= 355, "{} 参数 schema 长到 {chars} 字：{params}", backend.label());
        }
    }

    // ───────────────────────── 闸门 ─────────────────────────

    /// **任何一条命令都问**，包括看起来最无害的 `Get-ChildItem`。
    ///
    /// 这一条是模块文档那两段（不做分类、只读也会泄露）的守卫。哪天有人加了一张
    /// 「只读不用问」的小表，这条会先红。
    #[tokio::test]
    async fn every_shell_command_asks_even_a_harmless_one() {
        let (ws, _dir) = workspace();
        let backend = host_backend();
        for command in [
            "echo hi",
            "Get-Content C:\\Windows\\win.ini",
            "Remove-Item -Recurse -Force C:\\随便",
            "winget list",
        ] {
            let args = json!({ "command": command });
            match Shell.gate(&args, &ctx_of(&ws)) {
                Ok(Gate::Ask(ask)) => {
                    assert_eq!(ask.kind, AskKind::Shell, "{command}");
                    assert_eq!(ask.preview, command, "框里摆的是逐字的命令");
                    let grant = ask.grant.expect("终端要给「本轮都允许」");
                    assert_eq!(
                        grant.key,
                        GrantKey::Scope(format!("shell:{}", display(ws.root()))),
                        "{command}：按起始目录放行"
                    );
                    assert_eq!(grant.label, "本轮都允许这个目录里的终端命令");
                    assert!(ask.persist.is_none(), "{command}：不许有「总是允许」");
                    assert!(ask.existing.is_none(), "{command}：终端没有旧内容");
                    assert!(
                        ask.summary.contains(command),
                        "{command}：摘要里要有命令：{}",
                        ask.summary
                    );
                    assert!(
                        ask.summary.contains(backend.label()),
                        "{command}：要说清用的是哪个 shell：{}",
                        ask.summary
                    );
                }
                Ok(Gate::Pass) => panic!("{command} 被放行了——这一档不许有不问的命令"),
                Err(e) => panic!("{command} 连解析都过不了：{}", e.message()),
            }
        }
    }

    /// 摘要里要有**真正会跑的**那个 shell 的绝对路径，和起进程的目录。
    #[tokio::test]
    async fn the_prompt_shows_the_exe_and_starting_directory() {
        let (ws, dir) = workspace();
        let backend = host_backend();
        let ask = match Shell.gate(&json!({ "command": "echo hi" }), &ctx_of(&ws)) {
            Ok(Gate::Ask(a)) => a,
            other => panic!("必须问：{other:?}"),
        };

        assert!(
            ask.summary.contains(&display(backend.exe())),
            "要给出解析后的绝对路径：{}",
            ask.summary
        );
        assert!(
            ask.summary.contains(&display(ws.root())),
            "默认从工作目录根上起：{}",
            ask.summary
        );
        let _ = dir;
    }

    // ───────────────────────── 参数 ─────────────────────────

    #[tokio::test]
    async fn an_empty_or_missing_command_is_refused() {
        let (ws, _dir) = workspace();
        for args in [
            json!({}),
            json!({ "command": "" }),
            json!({ "command": "   \n\t " }),
            json!({ "command": 7 }),
        ] {
            let e = Shell
                .gate(&args, &ctx_of(&ws))
                .expect_err("空命令/类型不对不该弹框");
            assert!(matches!(e, ToolFailure::Failed(_)), "{args}：{e:?}");
        }
    }

    #[tokio::test]
    async fn a_command_over_the_length_cap_is_refused() {
        let (ws, _dir) = workspace();
        let args = json!({ "command": "a".repeat(limits::CMD_ARGS_BYTES + 1) });
        let e = Shell.gate(&args, &ctx_of(&ws)).expect_err("太长");
        assert!(e.message().contains("太长"), "{}", e.message());
    }

    /// `cwd` 和 `kivai_run_command` 用同一套 `resolve`：越界是拒绝、不存在是失败。
    /// 但**这只是起点**，不是安全边界——模块文档里那段话不能被这条测试读成「沙箱」。
    #[tokio::test]
    async fn cwd_outside_the_workspace_is_refused() {
        let (ws, _dir) = workspace();

        let outside = std::env::temp_dir().display().to_string();
        let args = json!({ "command": "echo hi", "cwd": outside });
        let e = Shell
            .gate(&args, &ctx_of(&ws))
            .expect_err("工作目录之外不该当起点");
        assert!(matches!(e, ToolFailure::Denied(_)), "越界是拒绝：{e:?}");

        let args = json!({ "command": "echo hi", "cwd": "no-such-dir" });
        let e = Shell
            .gate(&args, &ctx_of(&ws))
            .expect_err("不存在的目录起不来");
        assert!(matches!(e, ToolFailure::Failed(_)), "不存在是失败：{e:?}");
    }

    /// 固定包装那几件事要在：UTF-8、清 `$LASTEXITCODE`、带出退出码。
    /// 这是**代码里写死的**，不是模型能给的东西。
    #[test]
    fn the_wrapper_sets_utf8_and_reports_the_exit_code() {
        let s = wrapped("Write-Output 'hi'");
        assert!(s.contains("Write-Output 'hi'"), "模型给的那条命令要原样在里面");
        assert!(s.contains("[Console]::OutputEncoding"), "{s}");
        assert!(s.contains("LASTEXITCODE"), "{s}");
        assert!(s.contains("exit 0"), "{s}");
        // 5.1 的 NativeCommandError 修正和「残留 LASTEXITCODE=0」的防线。
        assert!(s.contains("NativeCommandError*"), "{s}");
        assert!(s.contains("$kivaiNative -ne 0"), "{s}");
    }

    /// 末尾是反引号时不追加后缀：追加会被续行吞进模型最后一条语句里。
    #[test]
    fn the_wrapper_leaves_a_trailing_backtick_alone() {
        let s = wrapped("Write-Output done `");
        assert!(!s.contains("NativeCommandError"), "不能追加后缀：{s}");
        assert!(!s.contains("kivaiOk"), "不能追加后缀：{s}");
        assert!(s.ends_with("Write-Output done `\n"), "{s}");
    }

    // ───────────────────────── 真的起进程 ─────────────────────────

    #[tokio::test]
    async fn a_command_runs_and_its_output_comes_back() {
        let (ws, _dir) = workspace();
        let backend = host_backend();
        let command = if backend.is_bash() {
            "echo kivai-shell-ok"
        } else {
            "Write-Output 'kivai-shell-ok'"
        };
        let text = Shell
            .run_with(&json!({ "command": command }), &ctx_of(&ws), &backend)
            .await
            .expect("shell 起得来");

        assert!(text.contains("退出码：0"), "{text}");
        assert!(text.contains("kivai-shell-ok"), "输出要回来：{text}");
        assert!(text.contains(&format!("命令：{command}")), "第一行是命令：{text}");
    }

    /// 输出按 UTF-8 读回来：PowerShell 的包装里那句 `[Console]::OutputEncoding` 不能只是摆设。
    #[tokio::test]
    async fn chinese_output_is_decoded_as_utf8() {
        let (ws, _dir) = workspace();
        let backend = host_backend();
        let command = if backend.is_bash() {
            "echo '中文输出'"
        } else {
            "Write-Output '中文输出'"
        };
        let text = Shell
            .run_with(&json!({ "command": command }), &ctx_of(&ws), &backend)
            .await
            .expect("起得来");
        assert!(text.contains("中文输出"), "中文要原样读回来：{text}");
        assert!(!text.contains("不是合法 UTF-8"), "不该回退到 lossy：{text}");
    }

    /// 退出码要带出来：`-Command` 自己不会把原生命令的退出码传出来，包装末尾那几行就是为这个。
    #[tokio::test]
    async fn a_nonzero_exit_code_is_reported() {
        let (ws, _dir) = workspace();
        let backend = host_backend();
        let text = Shell
            .run_with(&json!({ "command": "exit 7" }), &ctx_of(&ws), &backend)
            .await
            .expect("起得来");
        assert!(text.contains("退出码：7"), "{text}");
        assert!(text.contains("失败"), "非零要显眼：{text}");
    }

    /// `cwd` 真的生效：相对路径落在给的那个目录里。
    #[tokio::test]
    async fn the_command_runs_in_the_cwd_it_was_given() {
        let (ws, dir) = workspace();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let backend = host_backend();
        let command = if backend.is_bash() {
            "printf hi > rel.txt"
        } else {
            "Set-Content -Path 'rel.txt' -Value 'hi'"
        };

        Shell
            .run_with(
                &json!({ "command": command, "cwd": "sub" }),
                &ctx_of(&ws),
                &backend,
            )
            .await
            .expect("起得来");

        assert!(
            sub.join("rel.txt").is_file(),
            "相对路径该落在 cwd 里，而不是 Kivai 自己的当前目录"
        );
    }

    /// **超时杀整棵树**，而且要说清输出可能不完整。
    #[tokio::test]
    async fn a_hung_command_is_killed_at_the_timeout() {
        let (ws, dir) = workspace();
        let marker = dir.path().join("marker.txt");
        let backend = host_backend();
        let command = if backend.is_bash() {
            "sleep 6; touch marker.txt"
        } else {
            "Start-Sleep -Seconds 6; Set-Content -Path 'marker.txt' -Value 'hit'"
        };

        let text = Shell
            .run_with(
                &json!({ "command": command, "timeout_ms": 1500 }),
                &ctx_of(&ws),
                &backend,
            )
            .await
            .expect("起得来");

        assert!(text.contains("超时"), "要说清是超时：{text}");
        assert!(text.contains("可能不完整"), "要提醒输出不完整：{text}");

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!marker.exists(), "整棵树必须被杀死——标记文件出现了就还有东西在跑");
    }

    /// **用户中断也一样杀树**，而且措辞是「中断」不是「超时」。
    #[tokio::test]
    async fn cancelling_kills_the_whole_tree_too() {
        let (ws, dir) = workspace();
        let marker = dir.path().join("marker.txt");
        let backend = host_backend();
        let command = if backend.is_bash() {
            "sleep 5; touch marker.txt"
        } else {
            "Start-Sleep -Seconds 5; Set-Content -Path 'marker.txt' -Value 'hit'"
        };

        let cancel = CancellationToken::new();
        let ctx = ToolCtx::reading(&ws, cancel.clone());
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            trigger.cancel();
        });

        let text = Shell
            .run_with(&json!({ "command": command }), &ctx, &backend)
            .await
            .expect("起得来");

        assert!(text.contains("用户中断"), "要说清是用户中断：{text}");
        assert!(!text.contains("超时"), "中断不是超时：{text}");

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!marker.exists(), "中断之后那棵树必须真的没了");
    }

    /// 两个后端各自至少跑通一条（没有的那个跳过）；证明确实按探测结果走，
    /// 而不是测试机碰巧只有一种。
    #[tokio::test]
    async fn git_bash_backend_runs_when_present() {
        let Some(backend) = git_bash_backend() else {
            return;
        };
        let (ws, _dir) = workspace();
        let text = Shell
            .run_with(
                &json!({ "command": "echo bash-ok && printf '中文\\n'" }),
                &ctx_of(&ws),
                &backend,
            )
            .await
            .expect("Git Bash 起得来");
        assert!(text.contains("退出码：0"), "{text}");
        assert!(text.contains("bash-ok"), "{text}");
        assert!(text.contains("中文"), "{text}");
        assert!(
            text.contains(&format!("程序：{}", display(backend.exe()))),
            "要写清用的是 Git Bash：{text}"
        );
    }

    #[tokio::test]
    async fn windows_powershell_51_backend_runs() {
        let Some(backend) = ps51_backend() else {
            return;
        };
        let (ws, _dir) = workspace();
        let text = Shell
            .run_with(
                &json!({ "command": "Write-Output 'ps51-ok'" }),
                &ctx_of(&ws),
                &backend,
            )
            .await
            .expect("5.1 起得来");
        assert!(text.contains("退出码：0"), "{text}");
        assert!(text.contains("ps51-ok"), "{text}");
        assert!(
            text.contains(&format!("程序：{}", display(backend.exe()))),
            "要写清用的是 Windows PowerShell 5.1：{text}"
        );
    }

    /// 5.1 的 NativeCommandError 修正和「残留 LASTEXITCODE」的防线。
    #[tokio::test]
    async fn powershell_51_exit_code_edges() {
        let Some(backend) = ps51_backend() else {
            return;
        };
        let (ws, _dir) = workspace();
        for (command, code) in [
            (r#"cmd /c "echo progress 1>&2 & exit 0" 2>&1"#, 0),
            (r#"cmd /c "echo progress 1>&2 & exit 0" 2>&1 | Select-Object -Last 3"#, 0),
            (r#"cmd /c "echo progress 1>&2 & exit 7" 2>&1"#, 7),
            (r#"cmd /c "exit 0"; Get-Item C:\kivai-no-such-file"#, 1),
            ("Get-Item C:\\kivai-no-such-file", 1),
            ("Write-Error 'failed'", 1),
            ("Write-Output done # comment", 0),
        ] {
            let text = Shell
                .run_with(&json!({ "command": command }), &ctx_of(&ws), &backend)
                .await
                .expect("起得来");
            assert!(
                text.contains(&format!("退出码：{code}")),
                "{command} 应该是 {code}：{text}"
            );
        }

        // 未完成的语句是解析错误：什么都不跑，exit 1（后缀不能被续行吞进去）。
        let text = Shell
            .run_with(
                &json!({ "command": "Write-Output ('ran' + '-before'); Get-ChildItem |" }),
                &ctx_of(&ws),
                &backend,
            )
            .await
            .expect("起得来");
        assert!(text.contains("退出码：1"), "{text}");
        assert!(!text.contains("ran-before"), "解析错误时前缀也不该执行：{text}");
    }
}
