//! 收工前的自动验证：这一轮真改过文件的话，替模型跑一遍项目自带的检查。
//!
//! ## 为什么要有它
//!
//! 模型改完代码说「改好了」这件事本身没有任何证据。真正有用的做法是
//! **收工前真的跑一遍编译器**：报错会回到它眼前，它才有机会自己修。提醒词做不到
//! 这一点——说「请检查一下」只会得到一句「我检查过了」。
//!
//! 所以这里只做**确定性**的事：项目里有 `Cargo.toml` 就跑 `cargo check`，
//! 有 `tsconfig.json` 和本地 `typescript` 就跑 `tsc --noEmit`。没有第三方配置，
//! 也没有让用户写脚本的入口。
//!
//! ## 什么时候跑
//!
//! 只有**深度AI 的父轮次**、并且这一轮有 [`Tool::mutates_files`] 的工具真正
//! 执行过、模型也不再调工具（准备收工）时。失败会回灌给模型，最多修
//! `VERIFY_MAX_ROUNDS` 轮；两轮还不过就停下来，让它如实告诉用户。
//!
//! 基础对话、子 Agent、做梦/压缩一律没有验证器：那些路要么没有写工具，要么
//! 「执行者不该自己给自己出结论」。
//!
//! ## 跑不起来不是失败
//!
//! 这台电脑上没装 cargo / node、项目里没装 typescript、检查超时被杀——这些都是
//! **环境**问题，不是模型这次改错了。那种情况静默跳过（只记日志）：把「没有
//! cargo」回灌给模型，它只会开始换着名字试各种命令，烧掉一整轮；把「编译超时」
//! 回灌给它，它只会去改一堆本来没问题的代码。
//!
//! [`Tool::mutates_files`]: crate::tools::Tool::mutates_files

use crate::agent::{TurnVerifier, VerifyFailure};
use crate::deep::program;
use crate::deep::skip_dirs::skip_dir;
use crate::deep::tools::run_command;
use crate::workspace::{display, Workspace};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

/// 一个项目跑一次检查最多多久。`cargo check` 全量冷编译可能几十秒；给足余量。
const CARGO_TIMEOUT: Duration = Duration::from_secs(300);
/// TypeScript 检查一般更快，但大项目也可能两分钟。
const TSC_TIMEOUT: Duration = Duration::from_secs(180);
/// 一份检查输出最多回灌多少字节（只留尾巴，报错在末尾）。
const OUTPUT_BYTES: usize = 48 * 1024;
/// 一次最多检查几个同类型的项目。单仓库 + 一两个子包，再多就不是「收工检查」了。
const MAX_PROJECTS: usize = 3;

/// 上一次对某个项目跑检查时的文件指纹和结局。
#[derive(Clone)]
struct Seen {
    fingerprint: u64,
    /// 当时这次检查的失败；`None` = 当时通过了。
    failure: Option<VerifyFailure>,
}

/// 同一条用户消息里可能验证不止一次（失败 → 模型接着改 → 再验证）。
///
/// 没有改动过的项目不必重跑：改 TypeScript 时 `cargo check` 的结果不会变，
/// 而它可能是这一轮最贵的一步。指纹只看源文件和项目清单的 `mtime + 大小`，
/// 走一遍目录比跑一遍编译器便宜得多。指纹一样时连上次的**失败**也一起复用，
/// 不能因为「没重跑」就把错误吞掉。
#[derive(Default)]
pub struct Verifier {
    seen: Mutex<HashMap<PathBuf, Seen>>,
}

#[async_trait::async_trait]
impl TurnVerifier for Verifier {
    async fn verify(
        &self,
        workspace: &Workspace,
        cancel: &CancellationToken,
    ) -> Vec<VerifyFailure> {
        let mut failures = Vec::new();
        for project in projects(workspace.root()) {
            if cancel.is_cancelled() {
                break;
            }
            let (program_name, args, timeout, label) = match &project.kind {
                Kind::Cargo => (
                    "cargo",
                    vec![
                        "check".to_string(),
                        "--message-format=short".to_string(),
                    ],
                    CARGO_TIMEOUT,
                    check_label("cargo check", workspace.root(), &project.dir),
                ),
                Kind::TypeScript => {
                    let Some(tsc) = local_tsc(&project.dir) else {
                        continue;
                    };
                    (
                        "node",
                        vec![
                            display(&tsc),
                            "--noEmit".to_string(),
                            "--pretty".to_string(),
                            "false".to_string(),
                        ],
                        TSC_TIMEOUT,
                        check_label("tsc --noEmit", workspace.root(), &project.dir),
                    )
                }
            };

            // 算不出可靠指纹（目录读不了）就老老实实跑检查，不拿「上次的结果」赌。
            let fingerprint = fingerprint(&project.dir, project.kind);
            if let Some(fp) = fingerprint
                && let Some(prev) = self
                    .seen
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&project.dir)
                    .cloned()
                && prev.fingerprint == fp
            {
                if let Some(failure) = prev.failure {
                    failures.push(failure);
                }
                continue;
            }

            let Ok(exe) = program::find_bare(program_name, workspace) else {
                // 工具链不在这台电脑上：不是这次改动的错。
                eprintln!("[验证] 找不到 {program_name}，跳过「{label}」");
                continue;
            };

            let outcome = match run_check(&exe, &args, &project.dir, timeout, cancel).await {
                CheckResult::Passed => None,
                CheckResult::Failed(output) => Some(VerifyFailure { label, output }),
                CheckResult::Skipped(why) => {
                    // 没跑成（超时/没有工具链/被取消）不代表代码是好的，
                    // 不记指纹，下一次该跑还是跑。
                    eprintln!("[验证] 「{label}」没跑成：{why}");
                    continue;
                }
            };
            if let Some(fp) = fingerprint {
                self.seen
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(project.dir.clone(), Seen { fingerprint: fp, failure: outcome.clone() });
            }
            if let Some(failure) = outcome {
                failures.push(failure);
            }
        }
        failures
    }
}

/// 和检查有关的文件指纹：只收这个项目真正会影响的文件，跳过生成物目录。
///
/// 只看 `mtime + 大小`。检查点也按同样的依据复用内容哈希；这里更进一步，
/// 只用来判断「要不要重跑」，算错了的代价是跳过一次检查，不是写坏文件。
fn fingerprint(dir: &Path, kind: Kind) -> Option<u64> {
    let mut items: Vec<(PathBuf, u64, u128)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = std::fs::read_dir(&d).ok()?;
        for entry in rd {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().to_string();
            let kind_ = entry.file_type().ok()?;
            if kind_.is_symlink() {
                continue;
            }
            if kind_.is_dir() {
                if !skip_dir(&name) {
                    stack.push(entry.path());
                }
                continue;
            }
            if !kind_.is_file() || !relevant(kind, &name) {
                continue;
            }
            let md = entry.metadata().ok()?;
            let mtime = md
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_nanos();
            items.push((entry.path(), md.len(), mtime));
        }
    }
    // 目录项返回顺序由文件系统决定，排序后指纹才稳定。
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = DefaultHasher::new();
    for (path, len, mtime) in items {
        path.hash(&mut h);
        len.hash(&mut h);
        mtime.hash(&mut h);
    }
    Some(h.finish())
}

fn relevant(kind: Kind, name: &str) -> bool {
    let (_, ext) = match name.rsplit_once('.') {
        Some(parts) => parts,
        None => return matches!(name.to_ascii_lowercase().as_str(), "cargo.lock" | "makefile"),
    };
    match kind {
        Kind::Cargo => matches!(
            ext.to_ascii_lowercase().as_str(),
            "rs" | "toml" | "lock"
        ),
        Kind::TypeScript => matches!(
            ext.to_ascii_lowercase().as_str(),
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "json" | "vue"
                | "svelte" | "astro"
        ),
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Cargo,
    TypeScript,
}

struct Project {
    kind: Kind,
    dir: PathBuf,
}

/// 在工作目录根和它的一级子目录里找项目。
///
/// 只看一级：一个正常的仓库，`Cargo.toml` / `tsconfig.json` 就在根或 `src-tauri`
/// 这种子目录里。递归扫的话，`node_modules` 里几百个 `tsconfig.json` 会把这一趟
/// 变成一次「全盘搜索」——而它不是这个功能该干的事。
fn projects(root: &Path) -> Vec<Project> {
    let mut dirs = vec![root.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut children: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.path())
            .filter(|p| {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                !matches!(
                    name.as_str(),
                    "node_modules"
                        | "target"
                        | "dist"
                        | "build"
                        | ".git"
                        | ".next"
                        | "coverage"
                        | ".venv"
                        | "venv"
                )
            })
            .collect();
        children.sort();
        dirs.extend(children);
    }

    let mut out = Vec::new();
    let mut cargo_n = 0;
    let mut ts_n = 0;
    for dir in dirs {
        if cargo_n < MAX_PROJECTS && dir.join("Cargo.toml").is_file() {
            cargo_n += 1;
            out.push(Project {
                kind: Kind::Cargo,
                dir: dir.clone(),
            });
        }
        if ts_n < MAX_PROJECTS
            && dir.join("tsconfig.json").is_file()
            && local_tsc(&dir).is_some()
        {
            ts_n += 1;
            out.push(Project {
                kind: Kind::TypeScript,
                dir,
            });
        }
    }
    out
}

/// 项目自己装的 TypeScript 编译器。**不认全局 `tsc`、也不走 `npx`。**
///
/// `npx` 在没装的时候会去下载一个——一次「收工检查」不该悄悄联网装包。项目里
/// 没有 `typescript` 时这项检查跳过。
fn local_tsc(dir: &Path) -> Option<PathBuf> {
    let tsc = dir.join("node_modules").join("typescript").join("lib").join("tsc.js");
    tsc.is_file().then_some(tsc)
}

fn check_label(name: &str, root: &Path, dir: &Path) -> String {
    let shown = dir.strip_prefix(root).ok().filter(|p| !p.as_os_str().is_empty());
    match shown {
        Some(rel) => format!("{name}（{}）", display(rel)),
        None => format!("{name}（项目根）"),
    }
}

enum CheckResult {
    Passed,
    Failed(String),
    Skipped(String),
}

async fn run_check(
    exe: &Path,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> CheckResult {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    // 和跑命令、后台命令同一条路：不弹窗、新进程组、整棵树进 job。
    let mut child = match crate::process_job::spawn_hidden(&mut cmd) {
        Ok(c) => c,
        Err(e) => return CheckResult::Skipped(format!("起不来：{e}")),
    };
    let pid = child.id();
    let out = Arc::new(Mutex::new(Tail::new(OUTPUT_BYTES)));
    let err = Arc::new(Mutex::new(Tail::new(OUTPUT_BYTES)));

    let mut drains = Vec::new();
    if let Some(pipe) = child.stdout.take() {
        drains.push(tokio::spawn(drain(pipe, Arc::clone(&out))));
    }
    if let Some(pipe) = child.stderr.take() {
        drains.push(tokio::spawn(drain(pipe, Arc::clone(&err))));
    }

    // 用户按停止时不能等到 `cargo check` 自己跑完：这跟一个前台工具一样，
    // 客户端不再等，也不留一个后台进程占着构建锁。
    let mut cancelled = false;
    let ended = tokio::select! {
        _ = cancel.cancelled() => {
            cancelled = true;
            None
        }
        r = tokio::time::timeout(timeout, child.wait()) => Some(r),
    };
    let (code, timed_out) = match ended {
        Some(Ok(Ok(status))) => (status.code(), false),
        Some(Ok(Err(e))) => return CheckResult::Skipped(format!("没等到它结束：{e}")),
        Some(Err(_)) => {
            let _ = child.start_kill();
            run_command::kill_tree(pid).await;
            let _ = child.wait().await;
            (None, true)
        }
        // 取消和超时走同一套收尾：杀整棵进程树，再把管道读干净。
        None => {
            let _ = child.start_kill();
            run_command::kill_tree(pid).await;
            let _ = child.wait().await;
            (None, false)
        }
    };

    for handle in drains {
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    }

    if cancelled {
        return CheckResult::Skipped("用户停止了这一轮".into());
    }
    if timed_out {
        // 超时**不算代码失败**：可能是第一次全量编译、项目太大，或者另一个
        // cargo 正占着构建锁。把它回灌给模型，它只会开始「修」一堆没问题的代码。
        return CheckResult::Skipped(format!(
            "跑了 {} 秒还没结束，已杀掉（可能是冷编译/项目太大/构建锁被占）",
            timeout.as_secs()
        ));
    }
    if code == Some(0) {
        return CheckResult::Passed;
    }

    let stdout = out
        .lock()
        .map(|t| t.text())
        .unwrap_or_else(|p| p.into_inner().text());
    let stderr = err
        .lock()
        .map(|t| t.text())
        .unwrap_or_else(|p| p.into_inner().text());
    let mut text = String::new();
    if !stdout.trim().is_empty() {
        text.push_str("（stdout）\n");
        text.push_str(stdout.trim_end());
        text.push('\n');
    }
    if !stderr.trim().is_empty() {
        text.push_str("（stderr）\n");
        text.push_str(stderr.trim_end());
        text.push('\n');
    }
    if text.trim().is_empty() {
        text.push_str("（没有任何输出，但退出码不是 0）\n");
    }
    if let Some(c) = code {
        text.push_str(&format!("\n退出码：{c}\n"));
    }
    CheckResult::Failed(text)
}

/// 只留最近 `cap` 个字节。编译器最关键的那句在末尾。
struct Tail {
    buf: std::collections::VecDeque<u8>,
    cap: usize,
}

impl Tail {
    fn new(cap: usize) -> Self {
        Self {
            buf: std::collections::VecDeque::new(),
            cap: cap.max(1),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        for &b in chunk {
            if self.buf.len() == self.cap {
                self.buf.pop_front();
            }
            self.buf.push_back(b);
        }
    }

    fn text(&self) -> String {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

async fn drain<R>(mut pipe: R, sink: Arc<Mutex<Tail>>)
where
    R: tokio::io::AsyncRead + Unpin,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-verify-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn finds_projects_at_the_root_and_one_level_down() {
        let dir = temp_dir("detect");
        std::fs::write(dir.join("tsconfig.json"), "{}").unwrap();
        let tsc_dir = dir.join("node_modules").join("typescript").join("lib");
        std::fs::create_dir_all(&tsc_dir).unwrap();
        std::fs::write(tsc_dir.join("tsc.js"), "").unwrap();

        let sub = dir.join("src-tauri");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let no_ts = dir.join("node_modules").join("other");
        std::fs::create_dir_all(&no_ts).unwrap();
        std::fs::write(no_ts.join("tsconfig.json"), "{}").unwrap();

        let found = projects(&dir);
        assert!(found.iter().any(|p| matches!(p.kind, Kind::Cargo) && p.dir == sub));
        assert!(found.iter().any(|p| matches!(p.kind, Kind::TypeScript) && p.dir == dir));
        assert!(
            !found.iter().any(|p| p.dir == no_ts),
            "node_modules 里的 tsconfig 不该被当成项目"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_tsc_means_no_typescript_check() {
        let dir = temp_dir("no-tsc");
        std::fs::write(dir.join("tsconfig.json"), "{}").unwrap();
        assert!(projects(&dir).is_empty(), "没装 typescript 的 tsconfig 不该触发检查");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 指纹只跟「这个项目会被什么影响」走：改 Rust 不该让 tsc 重跑，
    /// `node_modules` 里的文件更不该算数。
    #[test]
    fn fingerprint_separates_project_kinds_and_skips_generated_dirs() {
        let dir = temp_dir("fp");
        std::fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.join("a.ts"), "export const a = 1;\n").unwrap();
        let nm = dir.join("node_modules").join("pkg");
        std::fs::create_dir_all(&nm).unwrap();
        std::fs::write(nm.join("x.ts"), "export const x = 1;\n").unwrap();

        let cargo1 = fingerprint(&dir, Kind::Cargo).unwrap();
        let ts1 = fingerprint(&dir, Kind::TypeScript).unwrap();

        // 改 Rust：Cargo 指纹变，TS 指纹不变。
        std::fs::write(dir.join("a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        let cargo2 = fingerprint(&dir, Kind::Cargo).unwrap();
        let ts2 = fingerprint(&dir, Kind::TypeScript).unwrap();
        assert_ne!(cargo1, cargo2, "改了 .rs 要重跑 cargo check");
        assert_eq!(ts1, ts2, "改了 .rs 不该重跑 tsc");

        // 改 node_modules：两边都不变。
        std::fs::write(nm.join("x.ts"), "export const x = 2;\n").unwrap();
        assert_eq!(fingerprint(&dir, Kind::TypeScript).unwrap(), ts2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tail_keeps_the_last_errors() {
        let mut t = Tail::new(8);
        t.push(b"old stuff");
        t.push(b"error: bad");
        assert_eq!(t.text(), "ror: bad", "只留最后 8 个字节");
    }

    /// 用 `where.exe` 当探针（和 `run_command` 的测试同一个理由：每台 Windows 都有，
    /// 退出码可控）。这条测的是 `run_check` 的骨架——退出码、输出回收、成功时静默。
    #[tokio::test]
    async fn a_failing_check_returns_its_output_and_a_passing_one_returns_nothing() {
        let exe = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap()
            .join("System32")
            .join("where.exe");
        let dir = temp_dir("run-check");
        let cancel = CancellationToken::new();

        let bad = run_check(
            &exe,
            &["kivai-definitely-not-here".into()],
            &dir,
            Duration::from_secs(10),
            &cancel,
        )
        .await;
        match bad {
            CheckResult::Failed(text) => {
                assert!(!text.trim().is_empty(), "失败必须带着它自己的输出回来");
            }
            _ => panic!("找不到的名字应该算失败"),
        }

        let good = run_check(
            &exe,
            &["cmd".into()],
            &dir,
            Duration::from_secs(10),
            &cancel,
        )
        .await;
        assert!(matches!(good, CheckResult::Passed), "退出码 0 就是通过");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn labels_say_which_directory_failed() {
        let root = Path::new(r"C:\work");
        assert_eq!(
            check_label("cargo check", root, root),
            "cargo check（项目根）"
        );
        assert_eq!(
            check_label("cargo check", root, &root.join("src-tauri")),
            "cargo check（src-tauri）"
        );
    }
}
