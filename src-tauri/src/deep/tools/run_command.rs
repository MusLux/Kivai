//! `kivai_run_command` —— 跑一条命令。**argv 数组，不过 shell。**
//!
//! ## 为什么必须补上这一个工具
//!
//! 在这之前，Kivai 能改自己的源码（`kivai_write_file`），但**改完没法验证**：
//! 不能 `cargo check`，不能看 `git diff` 确认自己改了什么。也就是说它写下的每一行
//! 都是没检查过的——「改 → 编译验证 → 读懂报错 → 再改」这个环，缺的正是这一步。
//!
//! ## 「不过 shell」是这一版唯一一条不能松的决定
//!
//! 参数是 `program` + `args[]`，**原样进 `CreateProcess`**。管道（`|`）、重定向
//! （`>`）、`&&`、变量展开、通配——一个都不认，它们只会变成一个普通的参数字符串
//! 被目标程序收到（然后多半报个参数错）。
//!
//! 为什么不让系统去拼命令行：**命令行是一条字符串**，而字符串要经过一层解析才能
//! 变成参数，那一层里塞着转义、引号、展开——「什么东西会变成什么」就不再是我能算
//! 出来的了。而用户在那个确认框里要判断的恰恰是「它到底要跑什么」。argv 数组没有
//! 这一层：**摆出来的那串参数就是收到的那些参数**，一个不多一个不少。
//!
//! 另一半是：**命令宿主（cmd / PowerShell / 脚本宿主）一律拒**，连问都不问
//! （见 [`program::bare_name`] 里那张名单）。不走 shell 就不能留一个「拿 shell 当
//! 程序名」的后门——`cmd /c "..."` 把一整条命令藏进一个参数里，那就全白做了。
//!
//! ## 白名单：少数命令不问，其余先问一次、可按程序本轮放行
//!
//! 用户 2026-10-17 定的是「只读白名单自动跑，其余弹框」。2026-11-29 复查后，
//! 白名单只留下 `git status/diff/log/show`（[`READONLY`]）。`cargo check` 被拿掉：
//! 它会执行 build script / proc macro、会写 `target\`，还能用 `--manifest-path`
//! 指到工作目录外——它和 `cargo build` 在「执行项目代码」这件事上没有本质区别。
//! 改完文件后的自动验证仍然会跑 `cargo check`（见 `deep/verify.rs`），但那是收工
//! 检查，不是模型自己发起的白名单命令。
//!
//! 白名单的判据**只在这一处**（[`is_readonly`]），而且判的就是 [`Plan::parse`]
//! 算出来的那一份：白名单认的是它、框里摆的是它、`run()` 跑的也是它。
//!
//! 白名单之外，用户点「本轮都允许这个程序」之后，这一轮里同一个**裸程序名**不再问
//! （放行 cargo 不含 git，见 [`crate::tools::confirm::GrantKey::Program`]）；没有
//! 跨轮放行。
//!
//! ⚠️ 白名单的语义是「**不会改你的源码、不动 git 历史**」，**不是「不碰磁盘」**：
//! `git status` 可能刷新 index。所以别把「有没有写盘」当成这一档的判据——
//! `--output=<文件>` 那种**顺手**把输出落到一个文件里的写法已经被单独堵掉了
//! （见 [`redirects_output`]）。白名单命令还会自动附加一组保护参数（见
//! [`hardened_git_argv`]）：关闭仓库配置里的 `core.fsmonitor`、外部 diff 和
//! textconv，避免一条「只读」命令被仓库自己的配置带出别的进程。
//!
//! ## 确认框里给的是「真正会跑的那份」
//!
//! `ask()` 摆出去的三样——命令行、解析后的**绝对**程序路径、工作目录——和 `run()`
//! 交给 `CreateProcess` 的是同一次计算的产物。名字解析在**我们手里**做而不是丢给
//! 系统，理由和 `launch.rs` 顶上那段一模一样：交给系统的查找顺序里有 PATH 和当前
//! 目录，而一个「框里写着 cargo、跑起来的是别的」正是这个框唯一要防的事。
//!
//! ## 它和 `kivai_shell` 是两件事，别混
//!
//! `kivai_shell`（[`super::shell`]）是**另一个**工具，专门跑终端命令（有 Git Bash 用 bash，没有用 PowerShell）。
//! 这一个仍然只收 argv、仍然拒命令宿主：`kivai_shell` 的存在不是这里放宽的
//! 理由。反过来，模型要的是管道、重定向、`&&`，或者要删文件、移动/改名、装程序
//! 的时候，该用它——那边按**目录**给「本轮都允许这个目录里的终端命令」，没有按
//! 程序放行这一档。
//!
//! ## 这一版**不做**的（别以为它有）
//!
//! - shell 的管道 / 重定向 / `&&`（不认，见上；那些走 `kivai_shell`）
//! - **持久 shell 会话**：`cd` 不跨调用。每次都是一条一次性命令，要在别的目录跑
//!   就把 `cwd` 给它；
//! - **后台命令不是服务管理器**：`background: true` 起的是**这一轮对话里的**任务，
//!   最多活 30 分钟、Kivai 退出就杀，不跨应用重启，也不是开机自启。前台默认等
//!   120 秒、最多 600 秒；后台那套时间见
//!   [`crate::tools::limits::BACKGROUND_TIMEOUT_DEFAULT`]；
//! - 网络管控：`git fetch` 会不会联网不在这一版的范围内；
//! - 白名单的界面编辑：这一版是代码里的常量，改名单要重新出包。
//!
//! ## 进程树：Job Object 为主，`taskkill /T` 兜底
//!
//! 起进程走 [`crate::process_job::spawn_hidden`]：`CREATE_SUSPENDED` 起来、先放进
//! job、再恢复线程。之后整棵树归 job 管，`JobChild` 析构（含 Kivai 自己崩了时
//! 句柄被内核关掉）就会一起结束。`taskkill /T` 仍然留在 [`kill_tree`] 里当兜底：
//! job 建不出来、放不进去的时候，至少还有原来那一手；两条都失败时进程会留下，
//! 比「悄悄假装杀掉了」诚实。

use super::{
    ConfirmationPolicy, Risk, Tool, ToolCtx, ToolLimits, arg_str, arg_str_opt, arg_usize_opt,
    human_size, limits,
};
use crate::deep::confirm::{Ask, AskKind, AutoScope, Gate, GrantKey, RoundGrant};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use crate::deep::program;
use crate::tools::console_text;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};

pub struct RunCommand;

/// 只读白名单：程序名（裸名、小写）→ 允许的**第一个参数**（精确匹配）。
///
/// 改这一份就是改「什么可以不问」，别处一律不许再判一次。现有的是用户定的最小集。
///
/// 只比第一个参数、而且是精确匹配（不是前缀）：`git push` 和 `git status` 的差别
/// 全在第一个参数上，前缀匹配会让 `status` 这条规则顺带放行未来的某个 `status-xxx`。
///
/// `cargo test` / `cargo build` / `cargo check` 都**不该**进这份名单：前两个会
/// 执行任意代码，`check` 也会跑 build script 和 proc macro、写 `target\`，还能用
/// `--manifest-path` 指到工作目录外。这一档要的是「不改你的东西」，而「编译一个
/// 会跑代码的东西」不在里面。改完文件后的自动验证由 `deep/verify.rs` 单独负责。
static READONLY: &[(&str, &[&str])] = &[("git", &["status", "diff", "log", "show"])];

/// 一次调用解析出来的、**真正要跑的那份东西**。
///
/// 只有 [`RunCommand::parse`] 造得出它，而它的三个字段各自都有出处：
/// `program` 是折过小写的裸名（白名单按它比）、`exe` 是解析后的绝对路径（摆给用户
/// 看的和执行的都是它）、`argv` 是模型给的那些参数（原样进 `CreateProcess`）。
pub(crate) struct Plan {
    /// 裸程序名（折过小写、去过 `.exe`）。白名单按它比对。
    program: String,
    /// 这台电脑上那个 exe 的绝对路径。**这就是会跑起来的那个东西。**
    exe: PathBuf,
    /// 参数数组，原样。
    argv: Vec<String>,
    /// 在哪儿跑（工作目录里的一个已存在的目录）。
    cwd: PathBuf,
    /// 最多等多久。后台那一档是「最多让它活多久」。
    timeout: Duration,
    /// 放到后台跑：不占住这一轮，输出之后用 `kivai_command_task` 取。
    background: bool,
}

/// 一次**准备执行**的进程：`kivai_run_command` 和 `kivai_shell` 共用的那一份。
///
/// 和 [`Plan`] 只差一个 `label`：`Plan` 的命令行是从 `program + argv` 拼出来的，
/// 而 shell 摆给用户看的是**模型写的那一条命令**，不是
/// `bash -c <命令>` 或 `powershell.exe -NoProfile … -Command …` 那一串固定包装。执行的那部分
/// （[`run_process`]）两个工具完全一样：超时、杀树、输出上限、编码、不弹黑框。
///
/// `label` 只用于**给人看**：确认框里摆的是它，结果第一行也是它。
pub(crate) struct Exec {
    /// 逐字的、摆给用户和模型看的那一条。执行走的是 `exe + argv`。
    pub label: String,
    /// 显示用的程序名（出错时那句「没能把「{}」跑起来」）。
    pub program: String,
    pub exe: PathBuf,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub timeout: Duration,
    /// 每条流留多少字节（头尾各一半）。原生工具永远是
    /// `CMD_OUTPUT_BYTES`（64 KB），扩展 `run` 可以按清单调高到 1 MB。
    /// 这个字段只影响**扩展自己**的那次调用，不改任何原生工具的限额。
    pub output_bytes: usize,
}

impl RunCommand {
    /// 解析这次的参数。`gate()` / `ask()` / `run()` 都走这一处。
    ///
    /// 顺序是刻意的：**任何一步失败都在碰进程创建之前收场**，被拒的调用一个进程都
    /// 不会起、一个事件都不会发。先看程序名（形状 → 解析成绝对路径），再看参数，
    /// 最后才是 cwd 和超时。
    fn parse(args: &Value, ctx: &ToolCtx<'_>) -> Result<Plan, ToolFailure> {
        let raw = arg_str(args, "program")?;

        // 形状不对（路径、脚本、命令宿主）是 `Denied`：换多少个说法都不会成，
        // 而且**连问都不问**——一个「cmd.exe 要不要允许」的框是在问错的问题。
        let program = program::bare_name(&raw).map_err(|m| ToolFailure::denied(m))?;

        let ws = ctx.ws()?;

        // 解析不到是 `Failed`：装好了、放进 PATH 就能成，它照着那句话改是能过的。
        // 那句里带着「我找过哪些目录」（`Searched::note`），用户自己能去核实。
        let exe = program::find_bare(&program, ws)
            .map_err(|searched| ToolFailure::failed(searched.note(&raw)))?;

        let argv = arg_list(args, "args")?;

        let background = match args.get("background") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(ToolFailure::failed(format!(
                    "参数 background 该是 true 或 false，收到的是 {other}。"
                )));
            }
        };

        let cwd = match arg_str_opt(args, "cwd") {
            // 走 `resolve`（要求**已经存在**）：要在那儿跑一条命令，那儿当然得是个
            // 真目录。越界是 `Denied`、不存在是 `Failed`——两种都由
            // `PathError → ToolFailure` 那个转换分好，这里不重新归类。
            Some(rel) => ws.resolve_scoped(&rel, ctx.mode)?,
            // 不给就是工作目录根：这是最常见的那一次（`cargo check` 就在那儿跑）。
            None => ws.root().to_path_buf(),
        };

        // `0` 当作「没给」：模型写 `"timeout_ms": 0` 想说的多半是「用默认的」，而
        // `Duration::ZERO` 会让每条命令一启动就被超时杀掉——那种症状（「什么命令都
        // 跑不起来」）极难查到是这儿。这一档不是安全边界（时间长短不改变能做什么），
        // 所以往默认靠是安全的。
        //
        // 后台那一档的上限是另一套：前台是「用户还坐在那儿等」，后台是「别让它
        // 变成永久孤儿」。两个数不能共用一个，否则前台能等十分钟、后台也只能活
        // 十分钟——那正好是全量测试跑不完的那种任务。
        let (default_timeout, max_timeout) = if background {
            (
                limits::BACKGROUND_TIMEOUT_DEFAULT,
                limits::BACKGROUND_TIMEOUT_MAX,
            )
        } else {
            (limits::CMD_TIMEOUT_DEFAULT, limits::CMD_TIMEOUT_MAX)
        };
        let timeout = match arg_usize_opt(args, "timeout_ms") {
            Some(ms) if ms > 0 => Duration::from_millis(ms as u64).min(max_timeout),
            _ => default_timeout,
        };

        Ok(Plan {
            program,
            exe,
            argv,
            cwd,
            timeout,
            background,
        })
    }

    /// 摆给用户看的那几行。
    ///
    /// 三样缺一不可：
    /// - **命令行**（[`command_line`]）：用户要判断的正是「这一条是不是我要跑的」；
    /// - **解析后的绝对路径**：这个功能唯一的保证就是「交给系统的那个字符串是我们
    ///   自己算出来的」，只给一个 `cargo` 的话，用户没东西可以对；
    /// - **工作目录**：同一条 `cargo check` 在不同目录下是两个完全不同的动作。
    pub(crate) fn brief_of(plan: &Plan) -> Ask {
        Ask {
            summary: format!(
                "{}：{}\n程序：{}\n工作目录：{}{}",
                if plan.background {
                    "在后台运行命令"
                } else {
                    "运行命令"
                },
                command_line(plan),
                display(&plan.exe),
                display(&plan.cwd),
                if plan.background {
                    format!("\n它不会占住这一轮；最多跑 {} 分钟。", plan.timeout.as_secs() / 60)
                } else {
                    String::new()
                },
            ),
            // 「会真正发生的那一份」——和 `fs_write` 的 `preview` 是同一个位置的东西。
            preview: command_line(plan),
            // 跑命令没有「旧内容」这回事：它不是覆盖一个文件，是去做一件事。
            existing: None,
            kind: AskKind::Run,
            // 放行的粒度是**程序名**（用户 2026-10-17 定的）：放行 cargo 之后这一轮的
            // cargo 不再问，而 git 照旧问。按 `AskKind::Run` 一档记的话，这一个按钮
            // 就是「这一轮所有命令都不再问了」——那不是他点的时候想的事。
            grant: Some(RoundGrant {
                key: GrantKey::Program(plan.program.clone()),
                label: "本轮都允许这个程序",
            }),
            // 跑命令也不给「总是允许」：跨轮持久放行只给 MCP 工具。命令的放行
            // 粒度是这一轮的程序名，换一句就清零——用户要的就是这个。
            persist: None,
            // 策略放行的是这一整档：所有不在白名单里的程序都不再问。程序名限制
            // 和脚本拦截在 `gate` 里，策略碰不到。
            scope: Some(AutoScope::KivaiCommand),
        }
    }
}

/// 参数总长那道闸。解析入口都走这一处，改的时候只需要想一次。
pub(crate) fn check_argv_len(argv: &[String]) -> Result<(), ToolFailure> {
    let total: usize = argv.iter().map(|a| a.len() + 1).sum();
    if total > limits::CMD_ARGS_BYTES {
        return Err(ToolFailure::failed(format!(
            "参数加起来有 {}，太多了（上限 {}）。一条命令不该有这么长——\
             要写这么多东西的话，用 kivai_write_file 写进一个文件。",
            human_size(total as u64),
            human_size(limits::CMD_ARGS_BYTES as u64),
        )));
    }
    Ok(())
}

/// 这一次调用要不要问用户——**白名单的唯一判据**。
///
/// 判的是 `plan`，而 `plan` 就是 `run()` 要跑的那一份。所以「不问」和「跑什么」是
/// 同一个东西推出来的，不会分家。
///
/// 名字这一头再折一次小写（`Plan::program` 本来就该是折过的，见 [`program::bare_name`]）：
/// 这是**冗余**的一步，留着是因为「按名字比对」这件事在 Windows 上必须自己折
/// （文件名不区分大小写），而这一行松掉的症状是「有的命令莫名其妙要问」或者更糟的
/// 「有的不问」。一次 `to_lowercase` 换掉这个可能，划算。
///
/// 方向只有一个：**认不出来的一律落到「要问」**（多问一次只是慢一点，少问一次是不可逆的）。
fn is_readonly(plan: &Plan) -> bool {
    let program = plan.program.to_lowercase();
    READONLY.iter().any(|(name, subs)| {
        *name == program
            && plan
                .argv
                .first()
                .map(|first| subs.iter().any(|s| s == first))
                .unwrap_or(false)
    }) && !redirects_output(&plan.argv)
        && git_args_are_safe(&plan.argv)
}

/// 白名单里的 git 参数里，有没有能把「只读」变成「读工作目录外 / 跑外部程序」的。
///
/// 白名单只认子命令，后面的参数是模型给的。下面这些不是「输出到文件」那么窄：
///
/// - `--no-index`：直接比较任意两个路径，能读工作目录外；
/// - `--ext-diff` / `--textconv`：执行仓库配置或 `.gitattributes` 里指定的程序；
/// - `--open-files-in-pager`：把文件交给 pager 打开；
/// - `-c` / `--config-env` / `--exec-path` / `--git-dir` / `--work-tree`：改 git
///   自己的配置、程序目录或仓库位置；
/// - `--pathspec-from-file`：从任意文件读 pathspec；
/// - `--output*`：写文件（旧的 [`redirects_output`] 已经挡了一层，这里再挡一次）。
///
/// 方向同样是 fail-closed：认不出来的一律落到「要问」。
fn git_args_are_safe(argv: &[String]) -> bool {
    !argv.iter().any(|arg| {
        let a = arg.to_ascii_lowercase();
        a == "--no-index"
            || a == "--ext-diff"
            || a == "--textconv"
            || a == "--open-files-in-pager"
            || a.starts_with("--open-files-in-pager=")
            || a == "-c"
            || a == "--config-env"
            || a.starts_with("--config-env=")
            || a == "--exec-path"
            || a.starts_with("--exec-path=")
            || a == "--git-dir"
            || a.starts_with("--git-dir=")
            || a == "--work-tree"
            || a.starts_with("--work-tree=")
            || a == "--pathspec-from-file"
            || a.starts_with("--pathspec-from-file=")
            || a.starts_with("--output")
    })
}

/// 给真正要跑的 git 参数加一层保护。
///
/// 白名单放行的是 `git status/diff/log/show`，但仓库自己的 `.git/config` 和
/// `.gitattributes` 还能让这些命令去启动外部程序：`status` 的 `core.fsmonitor`、
/// `diff`/`log`/`show` 的 `diff.external` 与 textconv。命令是在用户确认/白名单之后
/// 跑的，保护参数必须跟着执行走，不能只写在提示词里。
///
/// 位置有讲究：`-c` 和 `--no-pager` 必须放在子命令之前；`--no-ext-diff` /
/// `--no-textconv` 放在子命令之后、模型参数之前，这样模型自己的参数仍然后来居上
/// （它明确要 `--ext-diff` 时，白名单会在 [`git_args_are_safe`] 那一步把它打回确认，
/// 不会走到这里还假装没看见）。
///
/// 这个函数对**所有** git 调用都生效，不只白名单：用户确认过的 `git push` 也不需要
/// fsmonitor，少一个仓库配置能带起来的进程没有坏处。
fn hardened_git_argv(argv: &[String]) -> Vec<String> {
    let Some(subcommand) = argv.first() else {
        return argv.to_vec();
    };
    let mut out = vec![
        "-c".to_string(),
        "core.fsmonitor=false".to_string(),
        "-c".to_string(),
        "core.quotepath=false".to_string(),
        "--no-pager".to_string(),
        subcommand.clone(),
    ];
    if matches!(subcommand.as_str(), "diff" | "log" | "show") {
        out.push("--no-ext-diff".to_string());
        out.push("--no-textconv".to_string());
    }
    out.extend_from_slice(&argv[1..]);
    out
}

/// 这次调用真正交给 `CreateProcess` 的参数。
///
/// 确认框/结果第一行仍然摆模型给的原参数（[`command_line`]）；这里只加不会扩大
/// 能力的保护参数。两者分开，是为了让「给人看的那条」保持短、可核对，而不是每次
/// 都拖着一串 `-c`。
fn exec_argv(plan: &Plan) -> Vec<String> {
    if plan.program.eq_ignore_ascii_case("git") {
        hardened_git_argv(&plan.argv)
    } else {
        plan.argv.clone()
    }
}

/// 参数里有没有「把输出写进一个文件」的味道。
///
/// 现在要堵的只有一族：`git diff --output=<文件>`（`--output=` 也挂在
/// `git log` / `git show` 上）。它会把输出**落进一个文件**——那就是一条绕开写文件
/// 确认闸门的路：同一个动作走 `kivai_write_file` 是要用户点头的，从这儿过去却不用。
/// 闸门只要有一条旁路就不再是闸门了，所以宁可多问一次。
///
/// 这是**启发式**，不是穷举（以后还有别的写法，见模块文档「遗留」那条的口气）。
/// 但方向是 fail-closed 的：认不出来的一律落到「要问」那一档。
fn redirects_output(argv: &[String]) -> bool {
    argv.iter()
        .any(|a| a.to_ascii_lowercase().starts_with("--output"))
}

/// 逐字的命令行，摆给用户和模型看的那一份。
///
/// 带空格或引号的参数加一层引号——这只是**给人看**的写法（真正执行走 argv 数组，
/// 不经过任何解析，所以这里的引号既不需要「转义正确」也不影响任何东西）。不加的话，
/// 一个含空格的路径看起来像两个参数，用户没法核对。
fn command_line(plan: &Plan) -> String {
    display_line(&plan.program, &plan.argv)
}

/// [`command_line`] 的本体。扩展 `run` 也用它拼确认框里那一行——同一种写法，
/// 不让两个地方各拼一份（拼出来的那一行要和真正执行的 argv 对得上）。
pub(crate) fn display_line(program: &str, argv: &[String]) -> String {
    let mut s = program.to_string();
    for a in argv {
        s.push(' ');
        if a.is_empty() || a.contains([' ', '\t', '"']) {
            s.push('"');
            s.push_str(&a.replace('"', "\\\""));
            s.push('"');
        } else {
            s.push_str(a);
        }
    }
    s
}

/// 从参数里取 `args` 那个字符串数组。
///
/// 缺了或者给了 `null` 当空——`git status` 这种一个参数都不要的命令很常见，为这个
/// 让整次调用失败没道理。
///
/// 给了别的形状（一个字符串、数组里混了数字）→ **报错并指出第几项**，不当成空。
/// 那种参数多半意味着模型想写 shell（`{"args": "status && rm -rf /"}`），而含糊地
/// 当成「没给」会把一条它以为会执行的命令**变成另一条**——它随后读到的输出对不上，
/// 而它没有任何办法发现这一点。
///
/// 每一项**不 `trim`**：参数是原样进 `CreateProcess` 的，一行的缩进、一段的空格都
/// 是内容的一部分。空串是**合法**参数（`git commit -m ""` 这种用法存在，而且在这儿
/// 没有歧义——一个空串就是一个空参数）。
fn arg_list(args: &Value, key: &str) -> Result<Vec<String>, ToolFailure> {
    let Some(v) = args.get(key) else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = v.as_array() else {
        return Err(ToolFailure::failed(format!(
            "参数 {key} 该是一个**字符串数组**（一个参数一项），收到的是 {v}。\
             注意这里不经过 shell：整条命令要拆成一个个参数分开给，\
             别把一整条命令写成一句。"
        )));
    };

    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let Some(s) = item.as_str() else {
            return Err(ToolFailure::failed(format!(
                "参数 {key} 的第 {} 项不是字符串（是 {item}）。每一项都得是字符串。",
                i + 1
            )));
        };
        out.push(s.to_string());
    }

    // 命令行总长也管一下。Windows 的上限是三万多个字符，超了 `CreateProcess` 会报一句
    // 很含糊的「命令行太长」——而那时候谁也说不清是哪一段长出去的。这个数远低于上限：
    // 一条命令到了 8 KB 就不是「一条命令」了。
    check_argv_len(&out)?;

    Ok(out)
}

#[async_trait::async_trait]
impl Tool for RunCommand {
    fn name(&self) -> &'static str {
        "kivai_run_command"
    }

    fn description(&self) -> &'static str {
        "在工作目录里跑**一条命令**，返回退出码、stdout、stderr。\
         ⚠️ 参数是 argv 数组，**不经过 shell**：管道、重定向、`&&`、通配符都不管用。\
         程序只给**名字**（如 cargo），路径、脚本、命令宿主（.bat / cmd / PowerShell）一律拒。\
         只读白名单（git status/diff/log/show）**不问**，自动关闭 fsmonitor、外部 diff、textconv；其余（含 cargo check）首次要**确认**，点「本轮都允许这个程序」后同程序本轮免问（git 放行不代 cargo）。\
         改完文件 Kivai 会自动检查，不必再请求 cargo check。一次一条，**cd 不跨调用**（换目录用 cwd）。默认等 120 秒（timeout_ms 最大 600），超时/中断杀整棵进程树，已读输出仍返回。\
         `background: true` 后台跑：立刻返回任务 id，用 `kivai_command_task` 取输出（action=output）或停（action=stop）；最多 30 分钟，Kivai 退出也杀。长任务用它。\
         ⚠️ **报错和警告在 stderr，stdout 空不代表没出错**。\
         cwd 默认限工作目录（或提示词里的 MCP 位置），完全权限任意位置；命令**不是沙箱**——被允许的命令远不止读文件。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "program": {
                    "type": "string",
                    "description": "程序名（如 cargo、git），不是路径；只在 PATH 和默认安装位置找 .exe。"
                },
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "参数，一项一个（如 [\"check\"]）；不要写管道、重定向、&&。"
                },
                "cwd": {
                    "type": "string",
                    "description": "在哪个子目录跑（相对工作目录或绝对路径）；不给就在根上。"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "毫秒。前台默认 120000（上限 600000）；后台默认及上限 30 分钟。"
                },
                "background": {
                    "type": "boolean",
                    "description": "true = 后台运行，立刻返回任务 id，用 kivai_command_task 取结果。默认 false。"
                }
            },
            "required": ["program"]
        })
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn risk(&self) -> Risk {
        // 和 `kivai_launch_app` 同一档：都是「让这台电脑上跑起一件事来」。
        // 比启动更进一步的是它**带着参数**，所以能做的事宽得多——但那是确认框要
        // 摆清楚的事（把命令行列出来），不是另开一档的理由。
        Risk::Execute
    }

    fn mutates_files(&self) -> bool {
        // 被跑起来的程序完全可能写盘（构建产物、日志、格式化）。它和写文件工具
        // 不是一个入口，但「目录里可能不一样了」这件事对检查点来说是一样的。
        true
    }

    /// 白名单命中的只读命令直接放行，其余要问——所以是 `PerCall`。
    fn confirmation(&self) -> ConfirmationPolicy {
        ConfirmationPolicy::PerCall
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            // 参数总长；和 `parse` 里那道 8 KB 检查是同一个数。
            max_input_bytes: Some(limits::CMD_ARGS_BYTES),
            // stdout / stderr 各留一份，所以总产出上限是两倍。
            max_output_bytes: Some(limits::CMD_OUTPUT_BYTES.saturating_mul(2)),
            timeout: Some(limits::CMD_TIMEOUT_DEFAULT),
            max_timeout: Some(limits::CMD_TIMEOUT_MAX),
            ..ToolLimits::default()
        }
    }

    /// 白名单在这一层判：不命中就直接 `Pass`，**连事件都不发、框都不弹**。
    ///
    /// 命中的话，`Ask` 带着的 `Plan` 和 `run()` 要跑的那个是同一份（`parse` 只走
    /// 一遍）——所以「框里写的那条」和「真跑的那条」不会分家。
    fn gate(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
        let plan = Self::parse(args, ctx)?;
        if is_readonly(&plan) {
            return Ok(Gate::Pass);
        }
        Ok(Gate::Ask(Self::brief_of(&plan)))
    }

    /// 走 `gate` 那条路时用不上这一条（它已经把 `Ask` 一起交出去了）。留着是为了守住
    /// trait 那条契约：`needs_confirmation()` 说 `true` 的工具必须说得出自己要干什么
    /// ——`ask` 的默认实现是**拒绝**，一个说不清的写工具在那边是「用不了」。
    /// 两条走的是同一个 [`RunCommand::brief_of`]，所以不会有第二种说法。
    fn ask(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        Ok(Self::brief_of(&Self::parse(args, ctx)?))
    }

    /// ⚠️ 这里**又解析了一遍**（`gate` 那头也解析过），和 `fs_write::target_of` 是
    /// 同一种做法。两次拿到的东西必须一样，而它们只可能因为**两次调用之间**这台电脑
    /// 变了而不一样（PATH 上多出一个同名的 exe、或者工作目录被删了）。
    ///
    /// 这条缝是承认的：白名单那一档两次调用挨着，缝是微秒级；要用户点头的那一档中间
    /// 隔着一次对话，而能动 PATH、或者能往 PATH 前面的目录里放一个 exe 的人，在这台
    /// 电脑上本来就已经能跑代码了。所以这里不假装它是零——只是它不值得为它换一版
    /// 从 `gate` 到 `run` 一路传 `Plan` 的管线。真到要收紧的那天，改动就在这两处。
    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let plan = Self::parse(args, ctx)?;
        execute(&plan, ctx).await
    }
}

/// `kivai_run_command` 的执行入口：把 [`Plan`] 包成一份 [`Exec`]，交给
/// [`run_process`]。
///
/// 包一层而不是让 `run_process` 直接收 `Plan`：`Plan` 的命令行是拼出来的，
/// 而 shell 那边命令行是模型原样给的，两者只有「怎么执行」这一半相同。
pub(crate) async fn execute(plan: &Plan, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
    if plan.background {
        return execute_background(plan, ctx).await;
    }
    let exec = Exec {
        label: command_line(plan),
        program: plan.program.clone(),
        exe: plan.exe.clone(),
        argv: exec_argv(plan),
        cwd: plan.cwd.clone(),
        timeout: plan.timeout,
        output_bytes: limits::CMD_OUTPUT_BYTES,
    };
    run_process(&exec, ctx).await
}

/// 后台那一档：把**已经解析好的** `exe + argv + cwd` 交给登记处，立刻返回。
///
/// 这里不重新解析任何东西——确认框里摆的那一条、前台会跑的那一条、后台交给
/// `CreateProcess` 的是同一份 [`Plan`]。
async fn execute_background(plan: &Plan, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
    let tasks = ctx.background_tasks.ok_or_else(|| {
        ToolFailure::denied(
            "这个环境不支持后台命令（只有在深度AI 的主对话里才能用）。\
             去掉 background 再试，它会等命令跑完再把结果给你。",
        )
    })?;
    let label = command_line(plan);
    let started = tasks
        .start(crate::tools::background::BackgroundSpec {
            label: label.clone(),
            program: plan.program.clone(),
            exe: plan.exe.clone(),
            argv: exec_argv(plan),
            cwd: plan.cwd.clone(),
            max_runtime: plan.timeout,
        })
        .await?;

    Ok(format!(
        "已经在后台启动「{label}」。\n任务 id：{}\nPID：{}\n最多跑 {} 秒（到点杀整棵进程树）。\n\n\
         它不占住这一轮：用 kivai_command_task（action=output）并带上这个 id 取**新**输出\
         （可以加 wait_ms 等一会儿），action=stop 停掉它。\
         不要直接重跑同一条命令——那会变成两个实例。\n",
        started.id,
        started
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "未知".into()),
        started.max_runtime.as_secs(),
    ))
}

/// 起进程、等着、把结果说成人话。**两个跑命令的工具共用这一份。**
///
/// 只有**起不来**才返回 `Err`。超时、用户中断、输出被截断、编码对不上——都不是
/// 「没成」：命令真的跑了、真的有输出，模型要读的正是那份输出。所以那几种都走
/// 正常的返回值，把「发生了什么」明写在里面。
pub(crate) async fn run_process(
    exec: &Exec,
    ctx: &ToolCtx<'_>,
) -> Result<String, ToolFailure> {
    let started = Instant::now();

    let mut cmd = tokio::process::Command::new(&exec.exe);
    cmd.args(&exec.argv)
        .current_dir(&exec.cwd)
        // stdin 给 null：不给的话，任何一句会问「要不要输入」的程序都会一直等下去
        // 直到超时——而用户看到的只是一条不动的命令。
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 兜底：这条路上任何提前退出（包括以后有人加了一个 `?`）都会把 `Child` 丢掉，
        // 而丢掉的时候这个标志会把直接子进程一起带走。
        .kill_on_drop(true);

    // git 的这些环境变量能把「在哪个仓库、用哪份 index/config」整个换掉：
    // `GIT_DIR` / `GIT_WORK_TREE` 指向工作目录外、`GIT_INDEX_FILE` 换 index、
    // `GIT_CONFIG_*` 注入配置。白名单和确认框判的是 cwd，真正跑的时候不能又被
    // 环境变量带到别处去。全部清掉，再显式关掉可选锁（`status` 本来会刷新 index）。
    if exec.program.eq_ignore_ascii_case("git") {
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
                cmd.env_remove(key);
            }
        }
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }

    // 起进 Job Object：它生的孩子自动是成员，`JobChild` 析构时整棵树一起没。
    // `spawn_hidden` 已经带上「不弹窗 / 新进程组」，这里不要再调 `hide_window`。
    let mut child = crate::process_job::spawn_hidden(&mut cmd).map_err(|e| {
        ToolFailure::failed(format!(
            "没能把「{}」跑起来（{}）：{e}",
            exec.program,
            display(&exec.exe)
        ))
    })?;

    let pid = child.id();
    let out = Arc::new(Mutex::new(Capped::new(exec.output_bytes)));
    let err = Arc::new(Mutex::new(Capped::new(exec.output_bytes)));

    // 两条管道要**同时**读。一条一条来的话，没在读的那条会写满自带的缓冲区，
    // 子进程就卡死在写那一句上——界面上看起来只是「很慢」，最后以超时收场，
    // 而真正的输出一个字也没读到。
    let out_task = child
        .stdout
        .take()
        .map(|pipe| tokio::spawn(drain(pipe, Arc::clone(&out))));
    let err_task = child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(drain(pipe, Arc::clone(&err))));

    // 等：正常结束 / 用户中断 / 超时。三种都不是「出错」，所以这里不 `?`。
    let ending = tokio::select! {
        r = child.wait() => match r {
            Ok(status) => Ending::Done(status),
            Err(e) => Ending::Lost(e.to_string()),
        },
        _ = ctx.cancel.cancelled() => Ending::Cancelled,
        _ = tokio::time::sleep(exec.timeout) => Ending::TimedOut,
    };

    // 「退出码那一行」和「为什么被杀掉」都从这一个 match 出来：两句话说的是同一件事
    // 的两面（它有没有跑完），分成两处算就有对不上的一天——那边写着「退出码 0」、
    // 这边写着「超时杀掉」，用户和模型都不知道该信哪一句。
    let (exit_line, killed) = match ending {
        Ending::Done(ref st) => (exit_line_of(st), None),
        Ending::Lost(ref why) => (format!("没能等到它结束：{why}"), None),
        Ending::Cancelled => (
            NO_EXIT_CODE.to_string(),
            Some("用户中断了这一轮（按了 Esc）".to_string()),
        ),
        Ending::TimedOut => (
            NO_EXIT_CODE.to_string(),
            Some(format!(
                "跑满 {} 秒还没结束，我按超时处理了",
                secs(exec.timeout)
            )),
        ),
    };

    // 中断 / 超时：**杀整棵进程树**。这里面最要紧的不是「界面别转着」（那是这一层
    // 自己的事），而是**别留下还在跑的东西**——用户按了 Esc 之后，任务管理器里那个
    // 进程必须真的没了。
    if killed.is_some() {
        // 先直接杀子进程（不依赖 taskkill 找得到），再顺着父子关系杀整棵树。
        let _ = child.start_kill();
        kill_tree(pid).await;
        // 收尸：不等这一下的话会留一个僵尸句柄，而 `Child` 析构时又会去动它。
        let _ = child.wait().await;
    }

    // 等两条管道读完。子进程一退，写端就关了，正常情况是立刻返回；给它一个上限，
    // 是因为有一种形状会挂住：孙子进程攥着管道的写端不放（`taskkill /T` 漏掉的那
    // 种），于是读永远不返回。等不到就直接拿已经读到的那部分——**一条转着不动的
    // 界面比一份不完整的输出糟得多**。
    for task in [out_task, err_task].into_iter().flatten() {
        let _ = tokio::time::timeout(limits::CMD_DRAIN_GRACE, task).await;
    }

    // 从共享的框里取（不是从 JoinHandle 取）：上面那一下超时了也照样拿得到已经
    // 读到的部分。这是「读的时候往一个共享的地方写」这个设计唯一的理由。
    let out = harvest(&out);
    let err = harvest(&err);
    let elapsed = started.elapsed();

    Ok(report(exec, &exit_line, &killed, &out, &err, elapsed))
}

/// `detach` 模式：在新控制台里起一个进程，**立刻返回 PID**。
///
/// 和 [`run_process`] 的差别全是「不等」带来的：不接管道、不设超时、不杀进程树，
/// 因此也没有取消这一说。Windows 上子进程在 Kivai 退出后继续运行——用户点的是
/// 「让它在自己的窗口里跑」，不是「替我跑一下」。
///
/// 只在扩展 `run` 的 `mode = "detach"` 里用；原生工具没有这条路。
pub(crate) fn spawn_detached(exec: &Exec) -> Result<String, ToolFailure> {
    let mut cmd = std::process::Command::new(&exec.exe);
    cmd.args(&exec.argv)
        .current_dir(&exec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 自己的控制台窗口：用户看得见它，也能在里面输入。不加这个标志的话，
        // 一个交互式程序会悄无声息地跑在后台，用户找不到它。
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }
    let child = cmd.spawn().map_err(|e| {
        ToolFailure::failed(format!(
            "没能把「{}」启动起来（{}）：{e}",
            exec.program,
            display(&exec.exe)
        ))
    })?;
    let pid = child.id();
    Ok(format!(
        "已在新控制台启动「{}」（PID {pid}）。它独立运行：Kivai 退出后仍然在跑，\
         输出不会回到这里。",
        exec.label
    ))
}

/// 这条命令是怎么结束的。
enum Ending {
    /// 它自己退出了，带着这个退出码。
    Done(std::process::ExitStatus),
    /// 等的时候出了错（句柄坏了这类）——「没等到」，不是「它失败了」。
    Lost(String),
    /// 用户按了 Esc。
    Cancelled,
    /// 跑满了 [`Exec::timeout`]。
    TimedOut,
}

/// 没跑完时那一行。写成常量是因为它有两个出处（超时、中断），而两处各写一份
/// 迟早会有一处写成「退出码：0」——那句话是**谎话**（它根本没退出来）。
const NO_EXIT_CODE: &str = "退出码：没有（它没有自己跑完）";

/// 退出码那一行。**非零要显眼**——模型靠它判断成败，写成中性的数字会被漏掉。
fn exit_line_of(st: &std::process::ExitStatus) -> String {
    match st.code() {
        Some(0) => "退出码：0（成功）".to_string(),
        Some(c) => format!("退出码：{c}（失败）"),
        // 没有退出码 = 被强行结束。Windows 上少见，但不是不可能。
        None => "退出码：没有（它被强行结束了）".to_string(),
    }
}

/// 把这一趟的结果拼成给模型看的文本。
fn report(
    exec: &Exec,
    exit_line: &str,
    killed: &Option<String>,
    out: &Capped,
    err: &Capped,
    elapsed: Duration,
) -> String {
    let mut s = String::new();
    s.push_str(&format!("命令：{}\n", exec.label));
    s.push_str(&format!("程序：{}\n", display(&exec.exe)));
    s.push_str(&format!("工作目录：{}\n", display(&exec.cwd)));
    s.push_str(&format!("用时：{} 秒\n", secs(elapsed)));
    s.push_str(exit_line);
    s.push('\n');

    // 被杀掉这件事要摆在输出**前面**：它是读下面那两段的前提（那段输出是不完整的）。
    if let Some(why) = killed {
        s.push_str(&format!(
            "\n⚠️ {why}——我把整棵进程树杀掉了，它没有跑完。\
             下面是你中断之前已经读到的部分，**可能不完整**。\
             要接着做的话，先看看已经拿到的够不够判断，别直接重跑（重跑会从零开始）。\n"
        ));
    }

    s.push_str(&stream_block("stdout", "普通输出", out));
    s.push_str(&stream_block("stderr", "报错和警告", err));

    // stdout 空着而 stderr 有东西——这是编译器最常见的样子，而且它**最容易被读错**：
    // 一条 `cargo check` 失败时 stdout 上只有一行 `Checking ...`（甚至什么都没有），
    // 真正的 `error[E0xxx]` 全在 stderr 上。不点破的话，模型会以为「输出是空的 = 没事」。
    if out.is_empty() && !err.is_empty() {
        s.push_str(
            "\n（注意：stdout 是空的、stderr 有内容。这不代表命令没出错——\
             编译器把报错和警告都写在 stderr 上。要看的是上面那一段。)\n",
        );
    }

    s
}

/// 一条流摆成一段。
fn stream_block(name: &str, what: &str, c: &Capped) -> String {
    let head_bytes = c.head_bytes();
    let tail_bytes = c.tail_bytes();
    let (head, head_kind) = console_text::decode(&head_bytes);
    let (tail, tail_kind) = console_text::decode(&tail_bytes);

    let mut s = format!("\n── {name}（{what}）──\n");
    if head.is_empty() && tail.is_empty() {
        s.push_str("（没有输出）\n");
    } else {
        push_para(&mut s, &head);
        if c.hidden > 0 {
            // 中间那段被丢掉了，而且**说清丢了多少、丢在哪儿**。不明说的话，模型会把
            // 头尾接起来读成一段连续的输出——那两句之间可能隔着好几百行。
            s.push_str(&format!(
                "……（这中间有 {} 没给你看）……\n",
                human_size(c.hidden as u64)
            ));
        }
        push_para(&mut s, &tail);
    }

    // 编码对不上要**明说**，但不能因此判断命令成败：这一段只管「字节怎么读」，
    // 成没成看上面的退出码。先把能解的按 GB18030 解掉；仍然解不干净才用 �。
    match head_kind.combine(tail_kind) {
        console_text::Decode::Utf8 => {}
        console_text::Decode::Gbk => s.push_str(
            "（这段不是 UTF-8，已按 GBK/GB18030 解码——中文 Windows 的控制台程序常这样\
             写输出。这只是编码选择，不代表命令成功还是失败；成没成看上面的退出码。）\n",
        ),
        console_text::Decode::Lossy => s.push_str(
            "（⚠️ 这段里有既不是合法 UTF-8、也不是合法 GBK/GB18030 的字节，已经用 � \
             替换掉了——多半是真的二进制输出，或者用了别的编码。这只是编码问题，\
             不代表命令成功还是失败；成没成看上面的退出码。）\n",
        ),
    }

    s
}

/// 拼一段正文，末尾补一个换行（`head` / `tail` 各自可能不以换行结尾）。
fn push_para(s: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    s.push_str(text);
    if !text.ends_with('\n') {
        s.push('\n');
    }
}

/// 一条流上读到的东西，**有上限，而且头尾各留一半**。
///
/// ## 为什么是头 + 尾，不是「只留开头」
///
/// 因为这类命令的关键信息**在末尾**：`cargo check` 的 `error[E0xxx]` 和那句
/// 「error: could not compile」都在最后几行，头里全是 `Compiling` 和警告。
/// 只留开头的话，模型手上是一份「看起来什么都没错」的输出——比截断本身糟得多。
///
/// 反过来，头也要留一点：第一条报错的位置、它说自己在编什么，都在那儿。
///
/// ## 超过上限之后**继续读**，只是不再存
///
/// [`drain`] 会一直读到 EOF。不这么做的话管道缓冲区会满（Windows 上 4 KB 上下），
/// 子进程就卡死在写输出那一句上——而它是个**快编完的编译**，杀掉它比读下去糟得多。
struct Capped {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    /// 头和尾之间被丢掉的字节数。**精确**：只在尾满了、要顶掉最旧的那一个时才加一。
    hidden: usize,
    /// 这一条流留多少字节（头尾各一半）。原生工具固定 64 KB；
    /// 扩展 `run` 按清单给，上限 1 MB。
    limit: usize,
}

impl Capped {
    fn new(limit: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            hidden: 0,
            // 一半一半，是因为这两头的重要性差不多，而一个「按内容判断哪头更重要」
            // 的启发式在这里只会多出一处说不清的行为。
            limit: limit.max(2),
        }
    }

    fn limit(&self) -> usize {
        self.limit
    }

    /// 收到一段新字节。
    fn push(&mut self, chunk: &[u8]) {
        let half = self.limit / 2;
        let mut rest = chunk;
        if self.head.len() < half {
            let take = (half - self.head.len()).min(rest.len());
            self.head.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
        for &b in rest {
            if self.tail.len() == half {
                self.tail.pop_front();
                self.hidden += 1;
            }
            self.tail.push_back(b);
        }
    }

    fn head_bytes(&self) -> Vec<u8> {
        self.head.clone()
    }

    fn tail_bytes(&self) -> Vec<u8> {
        self.tail.iter().copied().collect()
    }

    /// 一个字都没读到。用它决定要不要说那句「stdout 空、stderr 有东西」。
    fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }
}

/// 把一条管道读干，边读边交给共享的那一份。
///
/// **必须排空**，哪怕早就超过上限了（见 [`Capped`] 上那段）。
///
/// 读到的东西先落进那个共享的框、而不是直接返回：主循环在超时/中断时**不会**等
/// 这个任务结束（那正是「挂住」的形状），而那时候框里已经有东西了——超时/中断之后
/// 还能把「它跑到一半吐了什么」交出去，靠的就是这一点。
async fn drain<R>(mut pipe: R, sink: Arc<Mutex<Capped>>)
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            // 0 是 EOF，`Err` 是管道坏了（进程被杀、句柄被关）。
            // **两种都是收工**：这里不是「出错」，已经读到的那些照样有用。
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // 锁只在 `push` 这一下进出，中间没有 `.await`——短临界区，不会
                // 把别的读者挡在 await 上。
                if let Ok(mut c) = sink.lock() {
                    c.push(&buf[..n]);
                }
            }
        }
    }
}

/// 把共享框里的东西取出来（换一个空的回去，之后写进来的就不再算了）。
///
/// 中毒（某个读者 panic 了）用 `into_inner` 兜住，不 `unwrap`：工具层不许 panic
/// （release 是 `panic = "abort"`，一次 panic 是整个应用消失），而不 unwrap 的
/// 写法在这儿也真的更好——已经读到的输出不该因为别的线程出了事就丢掉。
fn harvest(m: &Arc<Mutex<Capped>>) -> Capped {
    let mut guard = m.lock().unwrap_or_else(|e| e.into_inner());
    let limit = guard.limit();
    std::mem::replace(&mut guard, Capped::new(limit))
}

/// 把时间说成人话。用一位小数：`120 秒` 和 `120.4 秒` 的差别在这儿是实话的区别。
fn secs(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64())
}

/// 让子进程**不弹黑框**。
///
/// GUI 进程起一个控制台程序时，Windows 默认会给它开一个控制台窗口——用户会看到
/// 一个黑框凭空闪出来（编译一次闪一次）。
///
/// 不用 `CREATE_NEW_CONSOLE`（另一个常见的错），那个正好是相反的：给子进程**开**一个。
///
/// `CREATE_NEW_PROCESS_GROUP`：让子进程自己成一个进程组。少了它的时候，用户发给
/// Kivai 的 Ctrl+C 会被那个程序一起收到（更糟的是反过来），而那种症状极难查。
#[cfg(windows)]
pub(crate) fn hide_window(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}

/// 非 Windows 上什么也不做。
///
/// 这个分支在本项目里永远不会走到（凭据那块是 DPAPI，整个应用就是 Windows 的），
/// 留着是为了让 `cfg` 两边都成立——和 `opener::shell_open` 那对同一个理由。
#[cfg(not(windows))]
pub(crate) fn hide_window(_cmd: &mut tokio::process::Command) {}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// 把一整棵进程树杀掉。**这是 Job Object 之外的兜底。**
///
/// 主路是 [`crate::process_job`]：起进程时就把它放进 job，析构/退出时内核收树。
/// 这里留着是因为 job 也有建不出来的可能（更老的 Windows 不允许嵌套 job、
/// 权限被改过……）；那时候至少还有 `taskkill /T`。
///
/// 为什么不是只用 `child.kill()`：那个在 Windows 上是 `TerminateProcess`，**只杀它
/// 自己**，孙子进程全活下来。这个用户踩过这个坑：一个孤儿 `llama-server` 把内存吃满，
/// 而且它被换进了 pagefile，任务管理器按内存排序的头几名里根本看不到它——查出来花了
/// 很久。所以「杀掉」这一步必须是**一棵树**，不是一条命。
///
/// `taskkill /T` 顺着父子关系一路杀下去，缺口是重新认爹的孙子；那正是 job 要补的。
///
/// 失败**忽略**：进程可能已经自己退了，那时候 `taskkill` 会报「找不到」——那是正常
/// 结果，不是错误。所以这里没有返回值，调用方也没东西可处理。
#[cfg(windows)]
pub(crate) async fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };

    let mut cmd = tokio::process::Command::new(taskkill_exe());
    cmd.args(["/T", "/F", "/PID"])
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut cmd);

    let _ = cmd.status().await;
}

/// 非 Windows 上没有这一步：`start_kill()` 已经把直接子进程带走了（Unix 上孙子进程
/// 会活下来，而这个项目不在那儿跑）。
#[cfg(not(windows))]
pub(crate) async fn kill_tree(_pid: Option<u32>) {}

/// `taskkill.exe` 的绝对路径。
///
/// 走 `%SystemRoot%\System32` 而不是让系统按 PATH 找：这是「杀干净」的最后一道，
/// 不该指望 PATH 上恰好没有别的 `taskkill`。
///
/// 取不到 `SystemRoot` 就退回裸名字——系统目录本来就在 PATH 上，而这条路**不是模型
/// 能影响的**（`pid` 是我们自己的，这个参数里没有一个字节来自模型），所以退一步
/// 不会有它自己的风险。
pub(crate) fn taskkill_exe() -> PathBuf {
    match std::env::var_os("SystemRoot") {
        Some(root) if !root.is_empty() => PathBuf::from(root).join("System32").join("taskkill.exe"),
        _ => PathBuf::from("taskkill.exe"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    /// 原生工具的那一档上限，头尾各一半（测试里按它算期望）。
    const HALF_CAP: usize = limits::CMD_OUTPUT_BYTES / 2;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-run-{tag}-{}",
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

    /// 手拼一个 `Plan`——用来测纯逻辑（白名单、命令行拼字），不碰这台电脑。
    ///
    /// `program` 传的是**裸名**（折过小写），和 `parse` 里的保证一致。
    fn plan_of(program: &str, argv: &[&str]) -> Plan {
        Plan {
            program: program.to_string(),
            exe: PathBuf::from(r"C:\fake").join(format!("{program}.exe")),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: std::env::temp_dir(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        }
    }

    /// 系统自带的一个探测程序：`where.exe`。
    ///
    /// 为什么拿它当探针：它在每一台 Windows 上都有（`System32` 里，而且 `System32`
    /// 永远在 PATH 上）、**输出是确定的**、而且**退出码能控**——给一个不存在的名字
    /// 就退 1 并往 stderr 写一句。一个能控退出码的真程序，比一个假的强得多。
    fn where_exe() -> PathBuf {
        system32().join("where.exe")
    }

    /// `System32` 的绝对路径（这几条测试的探针全在里面）。
    fn system32() -> PathBuf {
        let root = std::env::var_os("SystemRoot").expect("Windows 上一定有 SystemRoot");
        PathBuf::from(root).join("System32")
    }

    /// `cmd.exe` 的绝对路径——**只给测试当探测程序用**。
    ///
    /// 生产路径上它是被 [`program::bare_name`] 拒掉的那一类（命令宿主，见那张名单）。
    /// 这里手拼 `Plan` 把 shell 交给它，是为了造出**子树**（`cmd` 再起 `ping`）——
    /// 「杀一棵树」这件事只有这样才测得出来。这个用法在 `run_command` 的正常流程里
    /// 走不通，也不该走通。
    fn cmd_exe() -> PathBuf {
        system32().join("cmd.exe")
    }

    /// 一个「等一会儿，然后写个文件」的探测命令。
    ///
    /// 用它测杀树：**那个文件永远不会出现**就是「整棵树真的死了」的证据——
    /// 只断言「返回得快」是测不出这件事的（界面不再等，后台照样能跑完）。
    fn marker_probe(dir: &Path, seconds: u8) -> Plan {
        Plan {
            program: "cmd".to_string(),
            exe: cmd_exe(),
            argv: vec![
                "/c".to_string(),
                format!(
                    "ping -n {seconds} 127.0.0.1 >nul & echo done> {}",
                    dir.join("marker.txt").display()
                ),
            ],
            cwd: dir.to_path_buf(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        }
    }

    fn marker(dir: &Path) -> PathBuf {
        dir.join("marker.txt")
    }

    // ───────────────────────── 后台 ─────────────────────────

    /// 后台是**另一套时间**：前台等两分钟、最多十分钟；后台默认和上限都是
    /// 三十分钟。共用一个数的话，全量测试那种任务正是十分钟跑不完的那一类。
    #[test]
    fn background_gets_its_own_timeout_scale() {
        let (ws, _dir) = workspace();
        let ctx = ctx_of(&ws);
        let fg = RunCommand::parse(&json!({ "program": "where", "args": ["cmd"] }), &ctx)
            .expect("where 在 PATH 上");
        assert!(!fg.background);
        assert_eq!(fg.timeout, limits::CMD_TIMEOUT_DEFAULT);

        let bg = RunCommand::parse(
            &json!({ "program": "where", "args": ["cmd"], "background": true }),
            &ctx,
        )
        .expect("where 在 PATH 上");
        assert!(bg.background);
        assert_eq!(bg.timeout, limits::BACKGROUND_TIMEOUT_DEFAULT);

        let too_long = RunCommand::parse(
            &json!({
                "program": "where",
                "args": ["cmd"],
                "background": true,
                "timeout_ms": 99_999_999u64
            }),
            &ctx,
        )
        .expect("where 在 PATH 上");
        assert_eq!(
            too_long.timeout,
            limits::BACKGROUND_TIMEOUT_MAX,
            "后台的上限就是三十分钟，不能靠 timeout_ms 无限延长"
        );
    }

    #[test]
    fn a_non_bool_background_is_a_normal_argument_error() {
        let (ws, _dir) = workspace();
        let ctx = ctx_of(&ws);
        let e = RunCommand::parse(
            &json!({ "program": "where", "args": ["cmd"], "background": "yes" }),
            &ctx,
        )
        .err()
        .expect("background 只认 true / false");
        assert!(e.message().contains("background"), "{}", e.message());
    }

    // ───────────────────────── 白名单 ─────────────────────────

    /// 白名单里的那几条不问。
    #[test]
    fn a_readonly_command_never_asks() {
        for sub in ["status", "diff", "log", "show"] {
            assert!(is_readonly(&plan_of("git", &[sub])), "git {sub} 该在白名单里");
        }
        // 后面还跟了普通参数也照样算（`git diff HEAD~1`、`git log --oneline -5`）
        assert!(is_readonly(&plan_of("git", &["diff", "HEAD~1"])));
        assert!(is_readonly(&plan_of("git", &["log", "--oneline", "-5"])));
    }

    /// 其余的一律要问。
    ///
    /// 两个方向都钉：只测「白名单命中」的话，一个「永远不问」的实现在这里照样是绿的
    /// ——而那正是这道闸门失效的样子（用户会以为自己在被保护着）。
    #[test]
    fn anything_else_asks() {
        // 同一个程序、别的子命令
        assert!(!is_readonly(&plan_of("cargo", &["check"])));
        assert!(!is_readonly(&plan_of("cargo", &["build"])));
        assert!(!is_readonly(&plan_of("cargo", &["test"])));
        assert!(!is_readonly(&plan_of("git", &["push"])));
        assert!(!is_readonly(&plan_of("git", &["commit", "-m", "x"])));
        assert!(!is_readonly(&plan_of("git", &["clean", "-fd"])));
        // 别的程序
        assert!(!is_readonly(&plan_of("python", &["-c", "1"])));
        assert!(!is_readonly(&plan_of("node", &["-e", "1"])));
        // 一个参数都不给：`cargo` 自己会打印帮助，但那是「不知道要干什么」，
        // 不该因为我们猜得出来它无害就放行
        assert!(!is_readonly(&plan_of("cargo", &[])));
        assert!(!is_readonly(&plan_of("git", &[])));
    }

    /// **精确匹配第一个参数**，不是前缀。
    ///
    /// 前缀匹配的话，`check` 这条规则会顺带放行以后任何一个 `check-xxx`——而那份
    /// 名单是「我确认过这几条只读」，不是「开头像的都可以」。
    #[test]
    fn the_subcommand_must_match_exactly() {
        assert!(!is_readonly(&plan_of("cargo", &["check-all"])));
        assert!(!is_readonly(&plan_of("git", &["statuses"])));
        assert!(!is_readonly(&plan_of("git", &["SHOW"])));
        // 子命令不在第一位（`git -c x=y status` 这种）：第一个参数是 `-c`，
        // 认不出来 → 问。而 `-c` 恰好是「临时改一条 config」的入口，问是对的。
        assert!(!is_readonly(&plan_of("git", &["-c", "core.pager=cat", "status"])));
    }

    /// **`--output=<文件>` 那一族要把白名单打掉**。
    ///
    /// 它是这条路上唯一的已知旁路：同一个动作走 `kivai_write_file` 要用户点头，
    /// 从 `git diff --output=x` 过去却不用——闸门有一条旁路就不再是闸门了。
    #[test]
    fn a_command_that_writes_a_file_loses_its_free_pass() {
        assert!(is_readonly(&plan_of("git", &["diff"])));
        assert!(!is_readonly(&plan_of("git", &["diff", "--output=oops.txt"])));
        assert!(!is_readonly(&plan_of("git", &["log", "--output", "x"])));
        assert!(!is_readonly(&plan_of("git", &["show", "--OUTPUT=x"])));
    }

    /// 能把「只读」变成「读工作目录外 / 跑外部程序」的 git 参数，一律打回确认。
    #[test]
    fn unsafe_git_options_lose_their_free_pass() {
        for args in [
            vec!["diff", "--no-index", "a.txt", "b.txt"],
            vec!["diff", "--ext-diff"],
            vec!["log", "-p", "--textconv"],
            vec!["show", "--open-files-in-pager=notepad"],
            vec!["status", "-c", "core.fsmonitor=true"],
            vec!["log", "--config-env=core.pager=cat"],
            vec!["diff", "--pathspec-from-file=outside.txt"],
        ] {
            assert!(
                !is_readonly(&plan_of("git", &args)),
                "git {args:?} 不该免确认"
            );
        }
    }

    /// 真正执行的 argv 多了一层保护参数；给人看的命令行仍是模型给的那条。
    #[test]
    fn git_execution_gets_hardened_but_the_label_stays_short() {
        let plan = plan_of("git", &["diff", "HEAD~1"]);
        assert_eq!(command_line(&plan), "git diff HEAD~1");

        let argv = exec_argv(&plan);
        assert_eq!(
            argv,
            vec![
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotepath=false",
                "--no-pager",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD~1",
            ]
        );
    }

    /// 程序名的大小写不该影响白名单。Windows 的文件名本来就不区分大小写，
    /// 折小写那一步在 `bare_name` 里，但这里再折一次也不会有错。
    #[test]
    fn the_program_name_is_folded_for_comparison() {
        assert!(!is_readonly(&plan_of("CARGO", &["check"])));
        assert!(is_readonly(&plan_of("Git", &["status"])));
    }

    // ───────────────────────── 解析与拒绝 ─────────────────────────

    /// 白名单命中的那一次，`gate` 给的就是 `Pass`——**连一个确认事件都不会发**。
    ///
    /// 这条**故意**不宽松：这台机器上解析不到 `git` 的话它会直接红。那不是测试
    /// 的毛病——那说明「看当前改动」这条最常用的只读命令在这台电脑上根本跑不起来，
    /// 本来就该有人去看一眼。
    #[tokio::test]
    async fn a_whitelisted_command_passes_the_gate() {
        let (ws, _dir) = workspace();
        let args = json!({ "program": "git", "args": ["status"] });
        match RunCommand.gate(&args, &ctx_of(&ws)) {
            Ok(Gate::Pass) => {}
            Ok(Gate::Ask(_)) => panic!("git status 在白名单里，不该弹框"),
            Err(e) => panic!("git status 连解析都过不了：{}", e.message()),
        }
    }


    /// `cargo build` 这种要弹框，而且框里摆的就是**要跑的那一份**。
    ///
    /// 顺带钉住「同一次计算」：`summary` 里的命令行和 `preview` 必须是同一条——
    /// 它们分开算的话，「框里写着 A、跑的是 B」就有了可能。
    #[tokio::test]
    async fn a_non_whitelisted_command_asks_with_the_command_line() {
        let (ws, _dir) = workspace();
        let args = json!({ "program": "where", "args": ["where"] });
        let ask = match RunCommand.gate(&args, &ctx_of(&ws)) {
            Ok(Gate::Ask(ask)) => ask,
            Ok(Gate::Pass) => panic!("where 不在白名单里，必须问"),
            Err(e) => panic!("where.exe 是系统自带的，不该解析不到：{}", e.message()),
        };

        assert_eq!(ask.kind, AskKind::Run);
        assert_eq!(ask.preview, "where where", "内容块摆的是逐字的命令行");
        assert!(ask.summary.contains("where where"), "摘要里也要有命令行");

        // 折大小写比：那个路径是从 PATH 上找出来的，它的**大小写是 PATH 上写着的样子**
        // （这台机器上 `%SystemRoot%` 是大写的 `C:\WINDOWS`，而 PATH 里那一条是
        // `C:\Windows`）。我们要的是「摆出来的是同一个文件」，不是「拼写恰好一致」。
        let wanted = display(&where_exe()).to_lowercase();
        assert!(
            ask.summary.to_lowercase().contains(&wanted),
            "要给出**解析后的绝对路径**（用户得有东西可以对照）：{}",
            ask.summary
        );
        assert!(ask.existing.is_none(), "跑命令没有「旧内容」这回事");
        let grant = ask.grant.expect("跑命令要给「本轮都允许」");
        assert_eq!(grant.key, GrantKey::Program("where".into()), "按程序名放行");
        assert_eq!(grant.label, "本轮都允许这个程序");
    }

    /// 给了路径的程序名是 `Denied`——而且**连框都不弹**。
    ///
    /// 「问不问」和「能不能」是两件事：`cmd.exe` / 一个路径名不该变成一个「要不要
    /// 允许」的问题——那等于把「这一档根本不做」说成「你说了算」。换多少个说法它都
    /// 不会成，所以要的是「别试了」，不是一个按钮。
    #[tokio::test]
    async fn a_forbidden_program_is_refused_without_asking() {
        let (ws, _dir) = workspace();

        for (label, args) in [
            (
                "命令宿主",
                json!({ "program": "cmd", "args": ["/c", "echo hi"] }),
            ),
            (
                "另一个命令宿主",
                json!({ "program": "powershell", "args": ["-Command", "echo hi"] }),
            ),
            ("路径", json!({ "program": r"C:\Windows\notepad.exe" })),
            ("脚本", json!({ "program": "build.bat" })),
        ] {
            let e = RunCommand
                .gate(&args, &ctx_of(&ws))
                .expect_err("这些都不该放行");
            assert!(
                matches!(e, ToolFailure::Denied(_)),
                "{label}：必须是拒绝（换说法也不会成），不是失败：{e:?}"
            );
        }
    }

    /// **被拒的那条路上，一个进程都没起。**
    ///
    /// 上面那几条测的都是「返回的是 `Denied`」——那证明不了它**没动手**：`parse` 万一
    /// 在拒绝之前就把进程起来了（顺序写反、或者哪天有人把 `run` 改成「先跑起来再校验」），
    /// 那些断言照样是绿的，而用户的盘上已经多了一个文件、屏幕上已经开了一个窗口。
    ///
    /// 所以这里让 `run()` 去跑一条**会留下痕迹**的命令（`cmd /c echo … > 标记文件`），
    /// 再断言那个痕迹**从没出现过**——痕迹不在，就是「真的没跑」最直接的证据。
    ///
    /// 用 `cmd` 而不是随便编一个名字，是因为它正是这条工具最想挡在外面的东西
    /// （`NEVER_A_PROGRAM` 里头的第一个）：这一条顺带说明那一层挡的不是「cmd 这个名字
    /// 不好看」，而是它真正能干的事。
    #[tokio::test]
    async fn a_refused_command_never_reaches_the_system() {
        let (ws, dir) = workspace();
        let mark = marker(dir.path());
        let args = json!({
            "program": "cmd",
            // 引号包住路径：临时目录里带空格的话，不带引号会写到别的地方去，
            // 而那个「别的地方」不存在，于是这条测试会**假绿**。
            "args": ["/c", format!("echo hit> \"{}\"", mark.display())],
        });

        let e = RunCommand
            .run(&args, &ctx_of(&ws))
            .await
            .expect_err("cmd 不该跑得起来");
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(
            !mark.exists(),
            "被拒的命令把痕迹留下了——说明进程是在拒绝之后才起的：{}",
            mark.display()
        );
    }

    /// 解析不到的程序是 `Failed`（**不是** `Denied`）：装好了、放进 PATH 就能成，
    /// 所以模型该做的是「换个程序或者告诉用户装一下」，不是「此路不通」。
    #[tokio::test]
    async fn a_program_that_is_not_installed_is_only_a_failure() {
        let (ws, _dir) = workspace();
        let args = json!({ "program": "kivai-definitely-not-installed" });
        let e = RunCommand
            .gate(&args, &ctx_of(&ws))
            .expect_err("这台电脑上没有这个程序");
        match e {
            ToolFailure::Failed(m) => assert!(
                m.contains("找过这些目录"),
                "要说清找过哪儿（用户能自己去核实）：{m}"
            ),
            ToolFailure::Denied(m) => panic!("这只是「没装」，不是「此路不通」：{m}"),
        }
    }

    /// `cwd` 走 `resolve`：**越界是拒绝**。
    ///
    /// 这一条是这一层的白名单本体——一条命令的工作目录决定它能看见什么，
    /// 所以它和 `kivai_read_file` 一样受工作目录限制。
    ///
    /// 两种失败都钉住，因为它们对应两句不同的话：**已经存在**但在外面（
    /// `Outside` → `Denied`，「我不去那里」）、和**根本不存在**（`Bad` → `Failed`，
    /// 「那儿没有这个目录」）。合成一句的话，模型分不清该换目录还是该换个地方。
    #[tokio::test]
    async fn cwd_outside_the_workspace_is_refused() {
        let (ws, _dir) = workspace();

        // `temp_dir()` 是工作目录的**父目录**，它确实存在（`resolve` 要 `canonicalize`）
        // ——所以这一条走的是 `Outside` 那一支，不是「找不到」。
        let outside = std::env::temp_dir().display().to_string();
        let args = json!({ "program": "where", "args": ["where"], "cwd": outside });
        let e = RunCommand
            .gate(&args, &ctx_of(&ws))
            .expect_err("工作目录之外不该跑得起来");
        assert!(matches!(e, ToolFailure::Denied(_)), "越界是拒绝：{e:?}");

        // 工作目录里一个不存在的子目录：这是「那儿没有」，不是「我不去」。
        let args = json!({ "program": "where", "args": ["where"], "cwd": "no-such-dir" });
        let e = RunCommand
            .gate(&args, &ctx_of(&ws))
            .expect_err("不存在的目录跑不起来");
        assert!(matches!(e, ToolFailure::Failed(_)), "不存在是失败：{e:?}");
    }

    /// 描述里那几件事必须写着，不然模型会一遍遍试它不做的事。
    #[test]
    fn the_description_warns_about_the_limits() {
        let d = RunCommand.description();
        for needle in ["不经过 shell", "名字", "确认", "stdout", "stderr", "120"] {
            assert!(d.contains(needle), "说明里少了「{needle}」：{d}");
        }
    }

    /// 说明和参数 schema 每轮都付；这次压短了，用预算钉住。
    #[test]
    fn the_description_stays_within_budget() {
        let d = RunCommand.description();
        assert!(
            d.chars().count() <= 620,
            "说明长到 {} 字：{d}",
            d.chars().count()
        );
        let params = RunCommand.parameters();
        let chars: usize = params["properties"]
            .as_object()
            .expect("properties 必须是对象")
            .values()
            .filter_map(|p| p["description"].as_str())
            .map(|s| s.chars().count())
            .sum();
        assert!(chars <= 215, "参数说明合计 {chars} 字：{params}");
    }

    // ───────────────────────── 参数 ─────────────────────────

    /// `args` 的形状不对要**指出第几项**，不能当成「没给」——那样会把一条它以为会执行
    /// 的命令变成另一条，而它没有任何办法发现。
    #[test]
    fn a_misshaped_args_list_is_reported_with_the_index() {
        let e = arg_list(&json!({ "args": "status && rm -rf /" }), "args")
            .expect_err("一整条命令写成一句，要拒");
        assert!(e.message().contains("字符串数组"), "{}", e.message());

        let e = arg_list(&json!({ "args": ["status", 7] }), "args").expect_err("第 2 项不是字符串");
        assert!(e.message().contains("第 2 项"), "{}", e.message());
    }

    /// 缺了、或者给了 `null`，都当空——`git status` 一个参数都不要。
    /// 空串是**合法**参数（`-m ""` 这种用法存在）。
    #[test]
    fn an_absent_args_list_is_empty_but_an_empty_string_is_a_real_argument() {
        assert_eq!(arg_list(&json!({}), "args").unwrap(), Vec::<String>::new());
        assert_eq!(arg_list(&json!({ "args": null }), "args").unwrap(), Vec::<String>::new());
        assert_eq!(
            arg_list(&json!({ "args": ["-m", ""] }), "args").unwrap(),
            vec!["-m".to_string(), String::new()]
        );
        // 不 trim：参数原样进 CreateProcess，空格就是内容
        assert_eq!(
            arg_list(&json!({ "args": ["  x  "] }), "args").unwrap(),
            vec!["  x  ".to_string()]
        );
    }

    /// 命令行拼字：带空格的加引号（只是给人看，不影响执行），没有别的东西。
    #[test]
    fn the_command_line_quotes_only_what_needs_it() {
        assert_eq!(command_line(&plan_of("cargo", &["check"])), "cargo check");
        assert_eq!(
            command_line(&plan_of("cargo", &["test", "--", "a b"])),
            r#"cargo test -- "a b""#
        );
        assert_eq!(command_line(&plan_of("git", &[])), "git", "没参数就不该多一个空格");
    }

    // ───────────────────────── 真的起进程 ─────────────────────────

    /// 退出码、stdout、stderr 三样都进结果。
    ///
    /// 探针给一个不存在的名字：`where` 会往 **stderr** 写一句错误并**退 1**。
    /// 这正是编译器那副样子（输出在 stderr、退出码非零），所以这条同时钉住了
    /// 「stderr 有内容时必须摆出来」和「非零退出码要显眼」。
    #[tokio::test]
    async fn the_exit_code_and_both_streams_are_in_the_result() {
        let (ws, dir) = workspace();
        let plan = Plan {
            program: "kivai-probe".to_string(),
            exe: where_exe(),
            argv: vec!["kivai-definitely-not-here".to_string()],
            cwd: dir.path().to_path_buf(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        };

        let text = execute(&plan, &ctx_of(&ws)).await.expect("where.exe 起得来");

        assert!(text.contains("退出码：1"), "退出码要进结果：{text}");
        assert!(text.contains("失败"), "非零退出码要显眼：{text}");
        assert!(text.contains("── stdout"), "两条流都要摆出来：{text}");
        assert!(text.contains("── stderr"), "两条流都要摆出来：{text}");
        assert!(
            text.contains("stdout 是空的、stderr 有内容"),
            "这一档最容易被读错（以为没输出就没出错），要点破：{text}"
        );
    }

    /// 退 0 的那一条：结果里要写「成功」。
    #[tokio::test]
    async fn a_zero_exit_code_reads_as_success() {
        let (ws, dir) = workspace();
        let plan = Plan {
            program: "kivai-probe".to_string(),
            exe: where_exe(),
            argv: vec!["where".to_string()],
            cwd: dir.path().to_path_buf(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        };

        let text = execute(&plan, &ctx_of(&ws)).await.expect("起得来");
        assert!(text.contains("退出码：0"), "{text}");
        assert!(text.contains("成功"), "{text}");
        // stdout 上有那个路径
        let block = text.split("── stdout").nth(1).expect("有 stdout 那一块");
        assert!(block.contains("where.exe"), "stdout 的内容要在里面：{text}");
    }

    /// `cwd` 真的生效：命令在哪儿跑，它的相对路径就落在哪儿。
    ///
    /// 这条不能用「给绝对路径」蒙过去——`cwd` 是 `current_dir` 设的，所以探针
    /// 写出来的是一个**相对**文件名，只有真的换过目录才会落在那个目录里。
    #[tokio::test]
    async fn the_command_runs_inside_the_cwd_it_was_given() {
        let (ws, dir) = workspace();
        let plan = Plan {
            program: "cmd".to_string(),
            exe: cmd_exe(),
            argv: vec!["/c".to_string(), "echo hi> rel.txt".to_string()],
            cwd: dir.path().to_path_buf(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        };

        execute(&plan, &ctx_of(&ws)).await.expect("起得来");
        assert!(
            dir.path().join("rel.txt").is_file(),
            "相对路径该落在 cwd 里，而不是 Kivai 自己的当前目录"
        );
    }

    /// **超时要把整棵树杀掉**，而且要把已经读到的输出交出去。
    ///
    /// 探针是「睡 5 秒然后写个文件」。超时定 1 秒，所以：
    /// - 那个文件**永远不该出现**——只断言「返回得快」测不出这件事（界面不等了，
    ///   后台照样能跑完，而那正是用户按了 Esc 之后最怕的形状）；
    /// - 结果里要明说超时了、以及「下面可能不完整」。
    #[tokio::test]
    async fn a_hung_command_is_killed_at_the_timeout() {
        let (ws, dir) = workspace();
        let mut plan = marker_probe(dir.path(), 6);
        plan.timeout = Duration::from_millis(700);

        let text = execute(&plan, &ctx_of(&ws)).await.expect("起得来");

        assert!(text.contains("超时"), "要说清是超时：{text}");
        assert!(text.contains("可能不完整"), "要提醒输出不完整：{text}");

        // 给它两秒：真跑完的话 `ping -n 6` 之外还会写下那个文件，那时候这条会红。
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            !marker(dir.path()).exists(),
            "整棵树必须被杀死——那个文件出现了就说明还有东西在跑"
        );
    }

    /// **用户中断也一样杀树**，而且要走「中断」那套说法（不是「超时」）。
    #[tokio::test]
    async fn cancelling_kills_the_whole_tree_too() {
        let (ws, dir) = workspace();
        let plan = marker_probe(dir.path(), 5);

        let cancel = CancellationToken::new();
        let ctx = ToolCtx::reading(&ws, cancel.clone());
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            trigger.cancel();
        });

        let text = execute(&plan, &ctx).await.expect("起得来");

        assert!(text.contains("用户中断"), "要说清是用户按的 Esc：{text}");
        assert!(!text.contains("超时"), "中断不是超时——两句话对应两个不同的下一步：{text}");

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!marker(dir.path()).exists(), "中断之后那棵树必须真的没了");
    }

    // ───────────────────────── 截断与编码 ─────────────────────────

    /// 头尾各留一半，中间丢掉的**数得准**。
    #[test]
    fn the_cap_keeps_both_ends_and_counts_what_it_hid() {
        let mut c = Capped::new(limits::CMD_OUTPUT_BYTES);
        let a = vec![b'a'; HALF_CAP];
        let b = vec![b'b'; HALF_CAP];
        let extra = 100usize;

        c.push(&a);
        c.push(&b);
        assert_eq!(c.hidden, 0, "刚好两份，一个字都不该丢");
        assert_eq!(c.head_bytes(), a);

        // 再来 100 个字节：它们进尾部，把尾部最旧的 100 个挤掉
        c.push(&vec![b'c'; extra]);
        assert_eq!(c.hidden, extra, "丢掉的数要精确");
        assert_eq!(c.head_bytes(), a, "头不动");
        let tail = c.tail_bytes();
        assert_eq!(tail.len(), HALF_CAP);
        assert_eq!(&tail[..HALF_CAP - extra], &b[..HALF_CAP - extra]);
        assert_eq!(&tail[HALF_CAP - extra..], &vec![b'c'; extra][..]);
    }

    /// 一次给过来的大块也要处理对：头先填满，剩下的全进尾。
    #[test]
    fn a_single_huge_chunk_is_split_across_both_ends() {
        let mut c = Capped::new(limits::CMD_OUTPUT_BYTES);
        let n = limits::CMD_OUTPUT_BYTES * 2;
        c.push(&vec![b'x'; n]);

        assert_eq!(c.head_bytes().len(), HALF_CAP);
        assert_eq!(c.tail_bytes().len(), HALF_CAP);
        assert_eq!(c.hidden, n - limits::CMD_OUTPUT_BYTES);
    }

    /// 输出超上限时，结果里要**明说中间有多少没给你看**，而且要说在头尾之间
    /// （不然头尾会被读成一段连续的输出）。
    #[tokio::test]
    async fn output_over_the_cap_says_how_much_was_hidden() {
        let (ws, dir) = workspace();
        // 3000 行 × 约 33 字节 ≈ 99 KB > 64 KB
        let plan = Plan {
            program: "cmd".to_string(),
            exe: cmd_exe(),
            argv: vec![
                "/c".to_string(),
                "for /L %i in (1,1,3000) do @echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            ],
            cwd: dir.path().to_path_buf(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        };

        let text = execute(&plan, &ctx_of(&ws)).await.expect("起得来");
        assert!(
            text.contains("中间有") && text.contains("没给你看"),
            "截断必须明说：{text}"
        );
    }

    /// 中文 Windows 的 GBK 控制台输出要**解出来**，而不是丢一串 � 出去。
    /// 两边都解不干净时才留替换符，并且仍然要明说。
    #[test]
    fn gbk_console_output_is_decoded_and_binary_is_still_flagged() {
        // 中文的 GBK 编码：这两对字节都不是合法 UTF-8
        let gbk = b"\xd6\xd0\xce\xc4";
        let (text, kind) = console_text::decode(gbk);
        assert_eq!(kind, console_text::Decode::Gbk, "GBK 字节要按 GB18030 兜底");
        assert_eq!(text, "中文", "能解出来就不该留下乱码");
        assert!(!text.contains('\u{fffd}'));

        let (text, kind) = console_text::decode("中文".as_bytes());
        assert_eq!(kind, console_text::Decode::Utf8);
        assert_eq!(text, "中文");

        let (text, kind) = console_text::decode(&[0xff, 0x00, 0xff]);
        assert_eq!(kind, console_text::Decode::Lossy);
        assert!(text.contains('\u{fffd}'), "两边都解不干净时要留下标记：{text}");
    }

    /// 两条流**互不挤占**：一条把额度吃满，另一条的额度照样在。
    ///
    /// 合用一份额度的话，一条话多的 stdout 会把 stderr 整个挤掉——而真正的报错
    /// 往往就在被挤掉的那一份里。
    #[tokio::test]
    async fn one_stream_cannot_eat_the_others_quota() {
        let (ws, dir) = workspace();
        let plan = Plan {
            program: "cmd".to_string(),
            exe: cmd_exe(),
            argv: vec![
                "/c".to_string(),
                "for /L %i in (1,1,3000) do @echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\
                 & echo THIS-MUST-SURVIVE 1>&2"
                    .to_string(),
            ],
            cwd: dir.path().to_path_buf(),
            timeout: limits::CMD_TIMEOUT_DEFAULT,
            background: false,
        };

        let text = execute(&plan, &ctx_of(&ws)).await.expect("起得来");
        assert!(
            text.contains("THIS-MUST-SURVIVE"),
            "stderr 的内容被 stdout 挤掉了——两份额度必须是分开的：{text}"
        );
    }
}
