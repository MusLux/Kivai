//! `kivai_open` —— 用系统默认的程序打开一个文件或目录。
//!
//! ## 这个工具和其他三个不一样，得说清楚
//!
//! 别的工具是**替模型看**（结果回灌进上下文）；这个工具是**替用户打开**——
//! 屏幕上弹出一个窗口，而模型什么也没看到。不说清楚的话，模型会调一次
//! `kivai_open` 然后煞有介事地总结文件里写了什么。所以它的说明里、以及它返回的
//! 文本里，都要写明「这一步不会把内容给我看到」。
//!
//! ## 为什么不用 `tauri_plugin_opener`
//!
//! 那个插件要取全局状态（`OpenerExt::opener()` 内部是 `state::<Opener<R>>()`），
//! 插件没注册时**直接 panic**。而本项目的 release profile 是 `panic = "abort"`——
//! 一次 panic 就是整个应用进程消失。工具层碰不到 tauri 的状态也不该碰（那样工具
//! 就没法离线单测了），所以直接用系统 API。
//!
//! 2026-10-16 之后那个插件**整个从依赖里去掉了**（没人用它，`lib.rs` 那边有说明），
//! 上面这段留着的意义变成了「以后谁想加它，得先过这一关」。
//!
//! ## 为什么不用 `cmd /C start`
//!
//! 那要过一遍命令行，于是路径里的 `%`、`&`、`^` 就得靠一层层的转义去猜，
//! 而这类「猜转义」的地方历史上一直是命令注入的老家。`ShellExecuteW` 收的是
//! 一个 UTF-16 字符串参数，没有命令行这一层，也就没有转义这回事。
//!
//! ## 可执行文件不打开
//!
//! 「打开」对 `.txt` 是弹记事本，对 `.exe` 是**运行它**。用户要的是让 AI 帮忙
//! 看电脑上的东西，不是让 AI 有机会启动程序——那是另一个档位的事，本版明确不做。
//! 这道名单就是那条线。

use super::{Risk, Tool, ToolCtx, arg_str};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use serde_json::{Value, json};
use std::path::Path;

pub struct Open;

/// 不给「打开」的扩展名。
///
/// 分三组看：**能直接跑起来的**（exe/com/scr/pif/bat/cmd）、
/// **脚本宿主会跑它的**（ps1/vbs/js/wsf/hta/jar）、
/// **本身就是某种指令的**（msi/reg/lnk/cpl/inf/url）。
/// 第三组最容易被忽略：`.reg` 双击就是往注册表里写东西，`.lnk` 双击就是执行它
/// 指向的程序——都不是「看」。
const BLOCKED_EXT: &[&str] = &[
    // 能直接跑起来
    "exe", "com", "scr", "pif", "bat", "cmd", "msc", // 脚本宿主
    "ps1", "psm1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "jar", // 本身就是指令
    "msi", "msp", "reg", "lnk", "cpl", "inf", "url", "gadget", "settingcontent-ms",
];

/// 这个路径是不是「打开 = 运行」的那一类。是的话返回小写扩展名。
///
/// `kivai_open` 用它挡执行；`kivai_output` 用它挡登记（登记了产出列表里就有一个
/// 点开即运行的按钮）；`open_output` 命令在真去调系统之前也用它。**同一份名单**，
/// 不能各写一份——漏一个扩展名就是一条能执行任意程序的旁路。
pub(crate) fn blocked_ext(path: &Path) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    BLOCKED_EXT.contains(&ext.as_str()).then_some(ext)
}

/// 「系统说没有关联程序」时可以退回记事本打开的扩展名。
///
/// 为什么要有这一条：`ShellExecuteW` 的 `open` 动词靠系统的文件关联。关联可能是
/// 坏的——最典型的是 `.json` 被某个装过又卸掉的软件（比如 After Effects）注册成
/// 自己的 ProgID，那个 `shell\open\command` 已经不存在，于是系统直接回 31，用户
/// 只看到一句「这种文件没有关联的程序」。这些扩展名都是纯文本，记事本是 Windows
/// 自带、不需要关联的兜底。
///
/// 二进制（图片、PDF、压缩包、视频）**不在这里**：把它们塞进记事本只会是一屏
/// 乱码，那不是「打开」，是把失败换了个样子。
const TEXT_EXT: &[&str] = &[
    "txt", "md", "markdown", "json", "jsonc", "log", "ini", "cfg", "conf", "toml", "yaml",
    "yml", "xml", "csv", "rs", "ts", "tsx", "py", "html", "css", "scss", "sql", "sh",
];

/// 没有关联程序时，这个文件能不能交给记事本。
///
/// 这里**再查一次** `blocked_ext`：就算以后有人往 `TEXT_EXT` 里加了 `.js` 之类的
/// 脚本扩展名，也不会从兜底这条路绕出「打开即运行」——名单只有一处，判据才只有一处。
fn text_fallback_ok(path: &Path) -> bool {
    if blocked_ext(path).is_some() {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| TEXT_EXT.contains(&ext.as_str()))
}

#[async_trait::async_trait]
impl Tool for Open {
    fn name(&self) -> &'static str {
        "kivai_open"
    }

    fn group(&self) -> Option<&str> {
        Some("apps")
    }

    fn group_label(&self) -> Option<&str> {
        Some("应用与文件打开")
    }

    fn description(&self) -> &'static str {
        "用**用户电脑上的默认程序**打开一个文件或目录（弹窗给用户看）。\
         默认权限只能打开工作目录（及提示词里列出的 MCP 位置）里的东西，\
         完全权限任意位置。\
         ⚠️ 这不会把文件内容给我看到——要内容用 kivai_read_file。\
         可执行文件和脚本（.exe / .bat / .ps1 / .lnk 等）一律不许打开。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要打开的文件或目录（相对或绝对路径）。"
                }
            },
            "required": ["path"]
        })
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let raw = arg_str(args, "path")?;
        let target = ctx.ws()?.resolve_scoped(&raw, ctx.mode)?;

        if let Some(ext) = blocked_ext(&target) {
            return Err(ToolFailure::denied(format!(
                "「{raw}」是 .{ext} 文件，打开它等于运行它，这我不能做。\
                 要看里面写了什么的话，文本文件用 kivai_read_file。"
            )));
        }

        let location = display(&target);
        let for_spawn = target.clone();
        tokio::task::spawn_blocking(move || shell_open(&for_spawn))
            .await
            .map_err(|e| ToolFailure::failed(format!("打开时出错：{e}")))?
            .map_err(ToolFailure::failed)?;

        Ok(format!(
            "已经把「{location}」交给系统打开了，用户那边的屏幕上应该弹出了对应的程序。\n\
             ⚠️ 这一步**没有**把文件内容给我看到。要内容的话用 kivai_read_file。"
        ))
    }
}

/// `pub(crate)`：`kivai_launch_app`（`tools::launcher`）用的是同一个封装。
///
/// 两处共用是必须的——错误码那张表、`ShellExecuteW` 的调用约定、以及「不用命令行、
/// 因此没有转义这一层」这几件事，各写一份就迟早有一份漏掉。两个工具的区别只在
/// **交给它的那个路径是怎么来的**：`kivai_open` 是自己解析出来的工作目录内的路径，
/// `kivai_launch_app` 是从开始菜单扫出来的那个快捷方式。
#[cfg(windows)]
pub(crate) fn shell_open(path: &Path) -> Result<(), String> {
    match shell_execute(&path.to_string_lossy()) {
        Ok(()) => Ok(()),
        // 31 = 没有关联的程序。纯文本退到记事本：用户要的是「看到这个文件」，
        // 不该因为系统里某个坏掉的 ProgID 就看不到。二进制和可执行文件不兜底，
        // 仍然把错误码原样报出去。
        Err(31) if text_fallback_ok(path) => open_in_notepad(path),
        Err(code) => Err(describe_shell_error(code)),
    }
}

/// 没有关联时用记事本打开。记事本从 Windows 3.0 起就在 `System32` 里，不依赖
/// 任何文件关联，也不经过命令行——`Command` 的 `arg` 自己处理引号，这里没有
/// 一层可以猜错转义的 shell。
#[cfg(windows)]
fn open_in_notepad(path: &Path) -> Result<(), String> {
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("系统没有为这种文件关联程序，改用记事本打开也失败了：{e}"))
}

/// 把一串东西交给 ShellExecute 的 `open` 动词——文件路径和网址都走这一条。
///
/// `shell_open` 与 [`shell_open_url`] 都只是它的一层薄包装：哪一个都必须过同一张
/// 错误码表、同一个调用约定，各写一份迟早有一份和另一份长得不一样。
///
/// 返回的是**原始错误码**而不是文案：只有文件那条路需要按 31 做记事本兜底，
/// 文案在两处出口用 [`describe_shell_error`] 统一生成。
#[cfg(windows)]
fn shell_execute(target: &str) -> Result<(), isize> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let file = wide(target);
    let verb = wide("open");

    // SAFETY: 两个 UTF-16 缓冲区都以 NUL 结尾，并且在这次调用期间一直活着
    // （`file` / `verb` 是本函数的局部变量，调用返回后才析构）。窗口句柄传空是
    // 文档允许的（没有父窗口），参数、目录同理。
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };

    // 文档规定：返回值 ≤ 32 表示失败（它其实是个错误码，不是句柄）。
    // 常见的 2 = 找不到文件、5 = 被拒绝、31 = 没有关联的程序。
    let code = rc as isize;
    if code <= 32 { Err(code) } else { Ok(()) }
}

/// 把 `ShellExecuteW` 的错误码翻成用户能看懂的一句话。
///
/// 文件那条路和网址那条路共用这一张表：错误码的解释只写一处，两个出口不会有一处
/// 说「没有关联」另一处说别的。
#[cfg(windows)]
fn describe_shell_error(code: isize) -> String {
    format!(
        "系统没能打开它（错误码 {code}{}）。",
        match code {
            2 => "，文件不见了",
            5 => "，系统拒绝了这次打开",
            31 => "，这种文件没有关联的程序",
            _ => "",
        }
    )
}

/// 用**系统默认浏览器**打开一个网址（浏览器工具地址栏最右边那个 ↗）。
///
/// 和 `shell_open` 走同一个 `ShellExecuteW`：给它的是一整串 URL，没有命令行这一层，
/// 所以网址里的 `&`、`%` 不需要（也不该）转义。
///
/// 这里**再挡一次协议**。调用方（`browser` 模块）已经把地址解析成 `Url` 并查过
/// `http`/`https` 了，但这是整个工程里唯一一处把字符串直接递给系统的地方——多一道
/// 检查没有谁吃亏，少一道就可能变成「网页让系统执行点什么」。
pub(crate) fn shell_open_url(url: &str) -> Result<(), String> {
    if !is_http_url(url) {
        return Err("只有 http / https 地址能交给系统浏览器打开。".to_string());
    }
    shell_open_str(url)
}

#[cfg(windows)]
fn shell_open_str(url: &str) -> Result<(), String> {
    shell_execute(url).map_err(describe_shell_error)
}

#[cfg(not(windows))]
fn shell_open_str(url: &str) -> Result<(), String> {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(cmd)
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("调 {cmd} 失败：{e}"))
}

/// `http://` / `https://` 开头（大小写不敏感）。不解析、不看主机名——正规的校验在
/// `browser::navigation_allowed` 那边，这里只挡「根本不是网址」的东西。
fn is_http_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// 非 Windows 上退回到系统自带的 opener。
///
/// 这个分支在本项目里永远不会走到（凭据加密那块是 DPAPI，整个应用就是 Windows
/// 的），留着是为了让 `cfg` 两边都成立、编译不会因为「只有 Windows 分支」而
/// 在别处被误改。
#[cfg(not(windows))]
pub(crate) fn shell_open(path: &Path) -> Result<(), String> {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(cmd)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("调 {cmd} 失败：{e}"))
}

/// 转成 NUL 结尾的 UTF-16。
///
/// 路径本身一定不含 NUL（文件系统不允许），所以这里不用为空字符单独处理——
/// 真要出现，`ShellExecuteW` 会在那里把字符串截断，那也是一次「找不到文件」，
/// 不会变成别的什么。
#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-open-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn file(&self, rel: &str, body: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::write(&p, body).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ctx_of(ws: &Workspace) -> ToolCtx<'_> {
        ToolCtx::reading(ws, tokio_util::sync::CancellationToken::new())
    }

    /// **关键的那条**：可执行的东西一律不打开。
    ///
    /// 「打开」对 `.txt` 是弹记事本，对 `.exe` 是运行它。这条锁的是这条线。
    /// 测试里只断言**被拒绝**，不真的去调系统——真调的话这个测试会弹出东西来。
    #[tokio::test]
    async fn executables_are_refused() {
        let tmp = TempDir::new("exe");
        tmp.file("evil.exe", "MZ");
        tmp.file("evil.bat", "@echo off");
        tmp.file("evil.ps1", "Write-Host");
        tmp.file("evil.lnk", "x");
        tmp.file("evil.reg", "Windows Registry Editor");
        let ws = Workspace::new(&tmp.0).unwrap();

        for name in ["evil.exe", "evil.bat", "evil.ps1", "evil.lnk", "evil.reg"] {
            let e = Open
                .run(&serde_json::json!({ "path": name }), &ctx_of(&ws))
                .await
                .unwrap_err();
            assert!(
                matches!(e, ToolFailure::Denied(_)),
                "{name} 必须是 Denied（策略挡下、没执行过）：{e:?}"
            );
            assert!(e.message().contains("kivai_read_file"), "{}", e.message());
        }
    }

    /// 大小写不能绕过名单。
    #[test]
    fn the_blocklist_is_case_insensitive() {
        assert!(BLOCKED_EXT.contains(&"exe"));
        let p = Path::new("C:\\x\\EVIL.EXE");
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap();
        assert!(BLOCKED_EXT.contains(&ext.as_str()));
    }

    /// 文本文件不在名单里——挡太宽等于这个工具没用了。
    #[test]
    fn ordinary_extensions_are_not_blocked() {
        for ext in ["txt", "md", "png", "jpg", "pdf", "rs", "ts", "json", "log"] {
            assert!(
                !BLOCKED_EXT.contains(&ext),
                "{ext} 不该在名单里，挡太宽了"
            );
        }
    }

    /// 没有关联时的记事本兜底只给纯文本，二进制和「打开即运行」的一律不给。
    ///
    /// 这条只是名单判断，不真的去开记事本——真开的话测试会弹出窗口。
    #[test]
    fn only_text_files_get_the_notepad_fallback() {
        for ext in ["json", "txt", "md", "toml", "yml", "log"] {
            let p = PathBuf::from(format!("C:\\x\\a.{ext}"));
            assert!(text_fallback_ok(&p), "{ext} 应该能退回记事本");
        }
        for ext in ["exe", "bat", "js", "ps1", "lnk", "png", "pdf", "mp4"] {
            let p = PathBuf::from(format!("C:\\x\\a.{ext}"));
            assert!(!text_fallback_ok(&p), "{ext} 不该退回记事本");
        }
    }

    /// 不存在的路径要在**调系统之前**被拦下——不然会弹出一句系统的报错框。
    #[tokio::test]
    async fn a_missing_path_fails_before_anything_is_launched() {
        let tmp = TempDir::new("missing");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = Open
            .run(&serde_json::json!({ "path": "没有这个.txt" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        // 走的是路径解析那条路，不是 `shell_open` 的错误码那条路
        assert!(!e.message().contains("错误码"), "不该走到启动那一步：{}", e.message());
    }

    /// 逃出工作目录要变成 `Denied`。
    #[tokio::test]
    async fn escaping_the_workspace_is_denied() {
        let tmp = TempDir::new("escape");
        let inner = tmp.0.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        tmp.file("secret.txt", "x");
        let ws = Workspace::new(&inner).unwrap();
        let e = Open
            .run(&serde_json::json!({ "path": "../secret.txt" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
    }

    /// ↗ 只接受网页地址：文件、脚本、`file:` 之类的一律不到系统那一步。
    #[test]
    fn only_web_addresses_go_to_the_system_browser() {
        assert!(is_http_url("https://example.com/a?b=1"));
        assert!(is_http_url("HTTP://Example.COM"));
        for bad in [
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "ms-settings:privacy",
            r"C:\Windows\System32\calc.exe",
            "",
        ] {
            assert!(!is_http_url(bad), "「{bad}」不该被当成网页地址");
        }

        // 拒绝的那一步要在**调系统之前**发生，所以这里能安全地真调一次。
        let e = shell_open_url("javascript:alert(1)").unwrap_err();
        assert!(e.contains("http"), "{e}");
    }

    #[tokio::test]
    async fn missing_path_argument_is_a_readable_error() {
        let tmp = TempDir::new("noarg");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = Open
            .run(&serde_json::json!({}), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("path"), "{}", e.message());
    }
}
