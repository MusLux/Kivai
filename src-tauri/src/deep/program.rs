//! 裸程序名（`cargo`）→ 这台电脑上那个 exe 的**绝对路径**。
//!
//! ## 为什么要有这一层
//!
//! `kivai_run_command` 收的是**名字**，不是路径。因为「跑命令」最危险的那一点是
//! 「它到底跑起来的是哪个 exe」，而名字交给系统去解析（CreateProcess 会按 PATH、
//! 当前目录、App Paths 一路找下去）的话，我们能摆给用户看的就只有一个名字——
//! 他要点的那一下就没东西可以对照。
//!
//! 所以解析在**我们手里**做：先按 PATH 找，再按一份兜底位置找，找到的绝对路径
//! 既拿去显示（`Ask::summary`）、也拿去执行（`Command::new`）。两处是**同一次
//! 计算**的产物——和 `launch::resolve`、`fs_write::target_of` 是同一个纪律。
//!
//! ## 兜底位置（PATH 之外）为什么必须有
//!
//! 因为 GUI 进程的 PATH 是**它启动那一刻**从系统拷来的：Kivai 开着的时候用户装了
//! Rust，那一轮 `cargo check` 就会「找不到 cargo」，而他在命令行里明明敲得动——
//! 这种「命令行能跑、这里说没有」最难查。兜底是几个「装了就在那儿」的地方，
//! 代价只有几次 `fs::metadata`。
//!
//! ## 只认 `.exe`
//!
//! `.bat` / `.cmd` / `.ps1` 那一类**一律不当程序**：跑起来的是**解释器**，而不是
//! 名字对应的那个程序——那正是 `launcher::is_forbidden` 挡在「启动应用」外面的
//! 一类（原文：「启动它就等于把『跑命令』这件事从后门放进来了」）。在专用工具这儿
//! 也一样：不走解释器，就没有「参数里夹一条别的命令」这回事。
//!
//! 于是 `.bat` 解析不到 → fail-closed，而不是「悄悄用 cmd 跑一下」。

use super::paths::{self, Workspace};
use std::path::{Path, PathBuf};

/// 找过哪些目录。**找不到的时候要把这份名单说出去**——「没找到 cargo」和
/// 「我找过 PATH 上的 12 个目录和 C:\Users\x\.cargo\bin，都没有」对用户是两件
/// 不同的事：前者像是这个功能坏了，后者他自己就能去核实。
pub struct Searched {
    dirs: Vec<PathBuf>,
}

impl Searched {
    /// 给模型和用户看的一句话。
    pub fn note(&self, name: &str) -> String {
        if self.dirs.is_empty() {
            return format!(
                "这台电脑上没找到 {name}.exe。而且**一个可以找的目录都没有**——\
                 环境变量 PATH 是空的，或者上面只有一个相对路径（那种目录的位置\
                 取决于进程当时在哪儿，不能拿来找程序）。这不太正常。"
            );
        }

        // 只列前几个：PATH 上十几个目录并不好看，而用户要看的是「找的地方对不对」，
        // 不是逐条核对。列不下就**明说还有几个**（这个项目的纪律：省略必须说清）。
        const LIST: usize = 6;
        let mut shown: Vec<String> = self
            .dirs
            .iter()
            .take(LIST)
            .map(|d| paths::display(d))
            .collect();
        shown.sort_unstable();
        let mut s = format!("这台电脑上没找到 {name}.exe。我找过这些目录：{}", shown.join("、"));
        if self.dirs.len() > LIST {
            s.push_str(&format!(
                "（一共 {} 个，这里只列了 {} 个。）",
                self.dirs.len(),
                LIST
            ));
        }
        s.push_str(
            "要是确实装了，看看它是不是装在别的地方、或者名字不叫这个——\
             这个工具只认 PATH 上（以及几个默认安装位置）的 .exe。",
        );
        s
    }
}

/// 找不到一个程序，可能有两种原因——**这两种对模型的意义完全不同**。
///
/// 所以这里分成两步、两个返回值，而不是一个含糊的 `Err(String)`：
/// [`bare_name`] 管「这个名字能不能当程序名」（不能就是**被拒**——换个说法也不会成），
/// 这一步管「这台电脑上有没有」（没有就是**失败**——装好了就能成）。
/// 调用方（`tools::run_command`）照这个分法回灌给模型那两档不同的提示。
/// 合成一个变体的话，模型会朝错的方向再试一遍（详见 `policy` 模块文档末尾那段）。

/// 一个名字**能不能当程序名**；能的话给出规范化的裸名。
///
/// 规范化只做一件小事：去掉尾部的 `.exe`、折成小写。模型写 `cargo.exe` 和写
/// `cargo` 想的是同一个东西，为这个把它拦下来不值得——而白名单是要按名字比对的，
/// 不折的话 `Cargo` 会漏过去（Windows 的文件名不区分大小写，按名字比对必须自己折）。
///
/// `Err` 里是**给模型看的一句话**，调用方把它翻成 `Denied`：
/// 形状不对的名字（路径、脚本、命令宿主）换多少个都不会成，不是「改参数再试」。
pub fn bare_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();

    // 看着像路径 → 单独拒。想给路径说明它要干的是**另一件事**（在某个目录里跑一个
    // 特定的东西），而一句含糊的「找不到 cargo」会把它引到「那我换个名字再试试」
    // 上去——用户会看着它一遍遍试。和 `launch::looks_like_a_path` 同一个理由。
    if looks_like_a_path(trimmed) {
        return Err(format!(
            "「{trimmed}」看着像个路径。这个工具只认**程序名**（PATH 上的东西，\
             例如 cargo、git），给路径不行——要跑某个目录里的东西，先想清楚那个\
             目录是不是工作目录，然后把程序名给出来。"
        ));
    }

    let lower = trimmed.to_lowercase();
    let bare = lower.strip_suffix(".exe").unwrap_or(&lower).to_string();
    if bare.is_empty() {
        return Err("程序名是空的。".to_string());
    }

    if let Some(ext) = Path::new(&bare).extension().and_then(|e| e.to_str())
        && SCRIPT_EXT.contains(&format!(".{ext}").as_str())
    {
        return Err(format!(
            "「{trimmed}」是脚本（.{ext}），不是程序，我不经解释器跑东西——\
             跑它就等于把「跑命令」从后门放进来了。要跑的是个程序（.exe）才行。"
        ));
    }

    if NEVER_A_PROGRAM.contains(&bare.as_str()) {
        return Err(format!(
            "「{trimmed}」是命令宿主/解释器那一类，我不经它跑东西——它能把一个参数\
             变成任意命令，那就等于绕开了「不走 shell」这件事。要跑的是真正的\
             程序（.exe）才行。"
        ));
    }

    Ok(bare)
}

/// 这些后缀一律不当「程序」。
///
/// 名单照着 `PATHEXT` 里 `.EXE` / `.COM` 之外的项来（那是一条系统环境变量，
/// 不是我们编的）：它们全都意味着「由某个解释器来读这个文件」。
const SCRIPT_EXT: &[&str] = &[
    ".bat", ".cmd", ".ps1", ".vbs", ".vbe", ".js", ".jse", ".wsf", ".wsh", ".msc",
];

/// 这些名字**一律拒**，连问都不问（裸名，已折小写、已去掉 `.exe`）。
///
/// 判据只有一条：**它能把一个参数变成任意命令**。`cmd /c "..."`、
/// `powershell -Command ...`、`wscript x.vbs` 都是把一整条命令藏进一个字符串参数
/// 里，用户在那个确认框里看到的是一串他没法判断的东西。既然这一版的决定是
/// 「argv 数组、不过 shell」，就不能留一个「拿 shell 当程序名」的后门。
///
/// ## 它和 `launch::is_forbidden` 的关系（两份名单，两个问题）
///
/// 那边挡的是「借快捷方式启动一个命令宿主」，`FORBIDDEN_STEMS` 里除了解释器**还混着
/// 一批改系统的工具**（`reg` / `sc` / `netsh` / `diskpart` / `schtasks` …）。那些
/// 在这一层**不该拒**：它们的效果**完整地摆在 argv 里**——确认框会摆出
/// `reg add HKCU\... /v X /d Y`，用户看得见它要动哪个键。看得见的东西要问，
/// 不是要拒。所以这一份**只**收解释器（那一类的问题是「argv 里看不出它会干什么」）。
///
/// 比那边的名字名单多出两条：`bash` 和 `hh`。它们是同一类（一个跑命令、一个能执行
/// 页面里的东西），只是那边只在 `.lnk` 的**内容**里搜（`FORBIDDEN_PROGRAMS`），
/// 名字那一关没写。
const NEVER_A_PROGRAM: &[&str] = &[
    // 命令宿主：给它一个参数，它替你跑一整条命令
    "cmd",
    "powershell",
    "pwsh",
    "wsl",
    "bash",
    "conhost",
    "wt",
    // 脚本宿主
    "wscript",
    "cscript",
    "mshta",
    "hh",
    // 借别人的手执行（LOLBin）
    "rundll32",
    "regsvr32",
    "msiexec",
    "installutil",
    "regasm",
    "regsvcs",
    "odbcconf",
    "cmstp",
    "pcalua",
    "forfiles",
    // 构建入口：target 里可以挂任意命令，和「跑一条命令」是同一件事
    "msbuild",
];

/// 名字里是不是带了「去哪儿找」的意思。
///
/// 分隔符、盘符、UNC 前缀、以及 Windows 上那几种「相对自己」的写法都算。
/// 这不只是风格问题：`Command::new("..\\x\\cargo")` 会**在工作目录里**找，
/// 而工作目录是用户给的——那等于把「跑哪个 exe」交给了工作目录的内容。
fn looks_like_a_path(name: &str) -> bool {
    name.contains(['/', '\\', ':'])
        || name.starts_with('.')
        || name.starts_with('~')
}

/// 按名字找一个可执行文件，返回它的绝对路径。
///
/// 收的是 [`bare_name`] 过了的**裸名**——调用方先过一遍那一关，是为了能按「被拒」
/// 还是「失败」分开答（见上面那段）。所以这里只要管找。
///
/// 找不到时给的是 [`Searched`]，里面带着**找过哪些目录**——那几个字要进给用户看的
/// 那句话里（`Searched::note` 负责拼）。
pub fn find_bare(bare: &str, workspace: &Workspace) -> Result<PathBuf, Searched> {
    let dirs = search_dirs(workspace);
    find_exe(&dirs, bare).ok_or(Searched { dirs })
}

/// 扩展 `run` 动作的程序解析：比 [`bare_name`] 宽两条，其余照旧。
///
/// 和原生 `kivai_run_command` 的差别只有**用户明确授权了 `process.run`** 这一条：
///
/// - 允许给**绝对路径**（必须是已存在的 `.exe` / `.com` 文件）。用户写扩展时常常
///   要固定某个装好的程序，而 PATH 上不一定有它。脚本仍然拒——`.bat` / `.ps1`
///   跑起来的是解释器，和「不经 shell 执行」冲突。
/// - 允许 `cmd` / `powershell` / `pwsh` 这三个**命令宿主**。扩展作者会想跑
///   `cmd /C ...`，那是他自己的选择；宿主去 System32 / WindowsPowerShell /
///   PowerShell 7 的安装位置找，不按 PATH 找，免得落进一个同名 exe。
///
/// 其余裸名走 [`find_bare`]：PATH + 兜底位置，工作目录里的搜索位置照样丢掉。
pub fn find_program(spec: &str, workspace: &Workspace) -> Result<PathBuf, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("程序名是空的。".to_string());
    }

    if looks_like_a_path(trimmed) {
        return absolute_program(Path::new(trimmed));
    }

    let lower = trimmed.to_lowercase();
    let bare = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".com"))
        .unwrap_or(&lower)
        .to_string();
    if bare.is_empty() {
        return Err("程序名是空的。".to_string());
    }

    if let Some(ext) = Path::new(&bare).extension().and_then(|e| e.to_str())
        && SCRIPT_EXT.contains(&format!(".{ext}").as_str())
    {
        return Err(format!(
            "「{trimmed}」是脚本（.{ext}），不是程序，我不经解释器跑东西。\
             要跑的是程序（.exe / .com），或者用清单里的命令宿主。"
        ));
    }

    if let Some(host) = command_host(&bare) {
        return Ok(host);
    }
    if matches!(bare.as_str(), "cmd" | "powershell" | "pwsh") {
        return Err(format!(
            "「{trimmed}」是命令宿主，但在这台电脑的系统安装位置没找到它。"
        ));
    }
    if NEVER_A_PROGRAM.contains(&bare.as_str()) {
        return Err(format!(
            "「{trimmed}」是命令宿主/解释器那一类，扩展不能这样启动它。\
             要用 shell 的话，清单里写 cmd / powershell / pwsh 之一。"
        ));
    }

    match find_bare(&bare, workspace) {
        Ok(exe) => Ok(exe),
        // `.com` 是 PATHEXT 里除 `.exe` 之外的另一个可执行后缀。原生
        // `kivai_run_command` 只认 `.exe`（行为不变），扩展 run 多认这一种。
        Err(searched) => find_com(&bare, workspace)
            .ok_or_else(|| searched.note(trimmed)),
    }
}

/// 在 PATH + 兜底位置里找一个 `<name>.com`。工作目录里的位置照样丢掉
/// （复用 [`search_dirs`] 的那道过滤）。
fn find_com(bare: &str, workspace: &Workspace) -> Option<PathBuf> {
    let file = format!("{bare}.com");
    search_dirs(workspace)
        .iter()
        .map(|dir| dir.join(&file))
        .find(|cand| cand.is_file())
}

/// 路径形式的程序：必须是已存在的普通文件，扩展名只认 `.exe` / `.com`。
///
/// **不**限制在工作目录里：用户授权 `process.run` 就是同意扩展跑这台电脑上的程序，
/// 再套一层目录限制只会让「装在 Program Files 里的那个工具」跑不起来。
fn absolute_program(path: &Path) -> Result<PathBuf, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("exe") | Some("com") => {}
        Some(other) => {
            return Err(format!(
                "「{}」是 .{other}，扩展 run 只跑 .exe / .com；脚本要经解释器，这里不提供。",
                path.display()
            ));
        }
        None => {
            return Err(format!(
                "「{}」没有扩展名；扩展 run 只跑 .exe / .com 文件。",
                path.display()
            ));
        }
    }
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("找不到「{}」：{e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("「{}」不是一个文件。", path.display()));
    }
    std::fs::canonicalize(path)
        .map_err(|e| format!("解析「{}」时出错：{e}", path.display()))
}

/// 三个命令宿主固定从系统安装位置找，**不按 PATH**：PATH 上可能先遇到一个
/// 同名的东西，而「cmd 到底是哪一个」不该由 PATH 的顺序决定。
fn command_host(bare: &str) -> Option<PathBuf> {
    let system_root = std::env::var_os("SystemRoot").map(PathBuf::from)?;
    let candidates: Vec<PathBuf> = match bare {
        "cmd" => vec![system_root.join("System32").join("cmd.exe")],
        "powershell" => vec![system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe")],
        "pwsh" => {
            let mut v = Vec::new();
            if let Some(program_files) = std::env::var_os("ProgramFiles") {
                v.push(
                    PathBuf::from(program_files)
                        .join("PowerShell")
                        .join("7")
                        .join("pwsh.exe"),
                );
            }
            v
        }
        _ => return None,
    };
    candidates.into_iter().find(|p| p.is_file())
}

/// 按顺序找的目录：PATH 上的在前，兜底位置在后。
///
/// 拆出来是为了**能测**：直接改进程的环境变量会让并行跑的测试互相打架
/// （`set_var` 在 Rust 2024 里是 `unsafe`，而且改的是整台进程的）。
///
/// 两道滤网都在 [`dirs_from`] 和 [`usable_dirs`] 里，理由各自写着。
fn search_dirs(workspace: &Workspace) -> Vec<PathBuf> {
    let path = std::env::var_os("PATH");
    let dirs = dirs_from(path.as_deref(), &fallback_dirs());
    usable_dirs(dirs, workspace)
}

/// [`search_dirs`] 的本体：合并 PATH 和兜底位置，去重，丢掉空的。
fn dirs_from(path: Option<&std::ffi::OsStr>, fallbacks: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            // 空项在 Windows 上**不是「没有」，是「当前目录」**——一个位置取决于
            // 进程当时在哪儿的东西，不能拿来找程序。相对的项同理（`bin` 也是
            // 「当前目录下的 bin」）。两种都丢掉，而不是留着碰运气。
            if !dir.as_os_str().is_empty() && dir.is_absolute() {
                push_unique(&mut dirs, dir);
            }
        }
    }
    for dir in fallbacks {
        if dir.is_absolute() {
            push_unique(&mut dirs, dir.clone());
        }
    }
    dirs
}

/// 往后加，已经有的不动。
///
/// 先到的赢（不是「后来的覆盖」）：PATH 在前、兜底在后，而**顺序是有意义的**——
/// PATH 上是用户自己配的，他改过 PATH 说明他想让那个赢。
fn push_unique(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.iter().any(|d| same_dir(d, &dir)) {
        dirs.push(dir);
    }
}

/// 两个目录是不是同一个（**折大小写**）。
///
/// 用字符串折而不是 `canonicalize`：这一层每跑一条命令都要走一遍，而 PATH 上十几个
/// 目录里难免有 `C:\Windows` 和 `c:\windows` 这种同一处的两种写法——它们是同一个
/// 目录（Windows 的文件系统不区分大小写），不去重的话那个目录会被找两遍。
/// 和 `paths::fold` 同一个理由。
fn same_dir(a: &Path, b: &Path) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .to_lowercase()
        .trim_end_matches(['\\', '/'])
        == b.as_os_str()
            .to_string_lossy()
            .to_lowercase()
            .trim_end_matches(['\\', '/'])
}

/// 把**工作目录里**的搜索位置滤掉。
///
/// 这是这一层唯一一处自己加的闸。工作目录是用户划给 AI 的地，**AI 在里面写得进东西**
/// ——PATH 上（或者兜底里）只要有一条落在那儿，它就能自己造一个 `cargo.exe`，
/// 于是「跑 cargo」跑起来的是它刚写下的那个。这和 `launch::apps_in` 里那道
/// 「开始菜单里有没有哪一条落在地里」是同一个形状、同一个理由。
///
/// 用 `looks_inside` 而不是 `inside`：这里的路径是 PATH 上传进来的字符串，没经过
/// `resolve`（也不该受工作目录限制——它们本来就在外面）。`looks_inside` 自己会先
/// 规范化，判不出来时返回 `true`（= 当成在里面，**丢掉**）：宁可少找到几个，
/// 也不能让一个判不出来的位置混过这一关。
fn usable_dirs(dirs: Vec<PathBuf>, workspace: &Workspace) -> Vec<PathBuf> {
    dirs.into_iter()
        .filter(|d| !workspace.looks_inside(d))
        .collect()
}

/// 老实找一遍：每个目录下看有没有 `<name>.exe`。
///
/// 找到的必须是**文件**（目录叫 `cargo.exe` 也算「有」，但 `Command::new` 拿它
/// 会失败——那时候用户看到的是「跑不起来」而不是「没找到」，两句话差得远）。
fn find_exe(dirs: &[PathBuf], bare: &str) -> Option<PathBuf> {
    let file = format!("{bare}.exe");
    dirs.iter()
        .map(|dir| dir.join(&file))
        .find(|cand| cand.is_file())
}

/// 几个「装了就在那儿」的兜底位置。
///
/// **每一条都要能说清它对的是哪种情况**，别放一个「顺手加上的」——这一层多一个
/// 目录，就多一处「名字解析到了用户没想到的地方」的机会。
fn fallback_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();

    // Rust 工具链：`rustup` 默认把 `%USERPROFILE%\.cargo\bin` 写进**用户** PATH，
    // 而上面那条「进程的 PATH 是它启动那一刻拷来的」意味着：Kivai 开着的时候装的
    // Rust，这一轮看不见。这就是这条兜底唯一对的情况。
    //
    // 没给 Git 也加一条：Git for Windows 的安装位置是**可选的**（这台机器就在
    // D:\Program Files\Git\cmd，不在 C:），而它本来就写进系统 PATH 了。硬编一个
    // C: 下的路径在这里一条都对不上，只会变成一处没人敢删的死代码。
    if let Some(home) = std::env::var_os("USERPROFILE") {
        v.push(PathBuf::from(home).join(".cargo").join("bin"));
    }

    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个自带清理的临时目录（和 `launcher.rs` / `fs_write.rs` 那几处同一个写法）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-program-{tag}-{}",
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

    /// 放一个空的 `.exe` 进去——`find_exe` 只要求它是个**文件**。
    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"").unwrap();
    }

    /// 正常的名字能解析成绝对路径。
    #[test]
    fn finds_an_exe_on_the_path() {
        let tmp = TempDir::new("hit");
        touch(tmp.path(), "kivai-fake-tool.exe");

        let got = find_exe(&[tmp.path().to_path_buf()], "kivai-fake-tool")
            .expect("明明就在那儿");
        assert_eq!(got, tmp.path().join("kivai-fake-tool.exe"));
        assert!(got.is_absolute(), "给出去给别人看的必须是绝对路径");
    }

    /// 大小写和尾部 `.exe` 都不该影响解析——Windows 的文件名本来就不区分大小写，
    /// 模型写 `Cargo.exe` 和写 `cargo` 想的是同一个东西。
    ///
    /// 折的是名字那一侧（`find_exe` 收到的是 [`bare_name`] 折过的裸名），而
    /// 磁盘上那个文件的写法是系统替我们对上的——所以这里摆的是同一个拼写。
    #[test]
    fn name_matching_ignores_case_and_a_trailing_exe() {
        let tmp = TempDir::new("fold");
        touch(tmp.path(), "kivai-fake-tool.exe");
        let dirs = [tmp.path().to_path_buf()];

        for spelling in ["KIVAI-FAKE-TOOL", "kivai-fake-tool.exe", "Kivai-Fake-Tool.EXE"] {
            let bare = bare_name(spelling).expect("这三种写法都是合法的名字");
            assert!(
                find_exe(&dirs, &bare).is_some(),
                "「{spelling}」应该也能解析到"
            );
        }
    }

    /// 找不到 → `Missed`，而且那份名单要**带上找过哪儿**（不然用户没法核实）。
    #[test]
    fn a_miss_says_where_it_looked() {
        let tmp = TempDir::new("miss");
        let dirs = [tmp.path().to_path_buf()];
        assert!(find_exe(&dirs, "kivai-not-here").is_none(), "不该找到");
        let note = Searched { dirs: dirs.to_vec() }.note("kivai-not-here");

        assert!(note.contains("kivai-not-here"), "要点名找的是谁：{note}");
        assert!(
            note.contains(&paths::display(tmp.path())),
            "要把找过的目录说出来：{note}"
        );
    }

    /// **找不到的原因要分得开**：形状不对是「被拒」（换说法也不会成），
    /// 找不到是「失败」（装好了就能成）。合成一个的话，模型会朝错的方向再试。
    ///
    /// 这里钉的是**这两关各答各的**：同一个调用先过 `bare_name`（形状），
    /// 过了才轮到 `find_bare`（找）。所以一个形状对、机器上没有的名字，两关的
    /// 结论正好相反——这正是调用方能分开答的前提。
    #[test]
    fn shape_and_lookup_are_answered_separately() {
        let ws = Workspace::new(&std::env::temp_dir()).expect("临时目录总是个好工作目录");
        let missing = "kivai-definitely-not-installed";

        assert!(
            bare_name(r"C:\Windows\notepad").is_err(),
            "给了路径，形状这一关就该拒"
        );
        let bare = bare_name(missing).expect("形状没问题");
        assert!(
            find_bare(&bare, &ws).is_err(),
            "形状过了，但机器上确实没有"
        );
    }

    /// **脚本不是程序**。`.bat` 那一类跑起来的是解释器，等于把「跑命令」从后门放进来。
    ///
    /// 这条刻意连「文件真的存在」都测：`kivai-fake-tool.bat` 就在那儿躺着，也必须拒。
    #[test]
    fn a_script_is_never_a_program() {
        for script in [
            "kivai-fake-tool.bat",
            "kivai-fake-tool.cmd",
            "kivai-fake-tool.ps1",
            "kivai-fake-tool.vbs",
            "kivai-fake-tool.wsf",
        ] {
            let e = bare_name(script).expect_err("脚本不该被当成程序名");
            assert!(e.contains("脚本"), "理由要说清是脚本：{e}");
        }
    }

    /// **命令宿主也不是程序**：`cmd /c "..."` 把一整条命令藏进一个参数里，
    /// 那就等于绕开了「不走 shell」这件事。这一档连问都不问。
    #[test]
    fn a_shell_is_never_a_program() {
        for shell in ["cmd", "cmd.exe", "CMD", "PowerShell", "pwsh", "wscript", "bash"] {
            let e = bare_name(shell).expect_err("{shell} 不该被当成程序名");
            assert!(e.contains("解释器"), "理由要点明是解释器那一类：{e}");
        }
    }

    /// 名字里带点的（`python3.11`）是合法的 exe 名，别把它当成后缀给砍了。
    #[test]
    fn a_dot_inside_a_name_is_not_an_extension() {
        assert_eq!(bare_name("python3.11").unwrap(), "python3.11");
        assert_eq!(bare_name("Cargo").unwrap(), "cargo");
        assert_eq!(bare_name("cargo.exe").unwrap(), "cargo");
        assert_eq!(bare_name("  cargo  ").unwrap(), "cargo");
    }

    /// 路径形状的名字直接拒——它想问的是另一件事，含糊的「找不到」会把它引到
    /// 「换个名字再试」上去。而且 `Command::new("..\\x")` 会在**工作目录**里找，
    /// 那等于把「跑哪个 exe」交给了工作目录的内容。
    #[test]
    fn a_path_shaped_name_is_refused() {
        for raw in [
            r"..\cargo",
            r"C:\Users\x\.cargo\bin\cargo",
            "sub/cargo",
            r"\\server\share\cargo",
            "./cargo",
            "~/cargo",
        ] {
            let e = bare_name(raw).expect_err("路径形状的名字要被拒");
            assert!(e.contains("路径"), "理由要点明是路径：{e}");
        }
    }

    /// 空名字给一句人话，别让 `Command::new("")` 那一步去报一个看不懂的错。
    #[test]
    fn an_empty_name_is_refused_with_a_sentence() {
        assert!(bare_name("   ").is_err());
        assert!(bare_name(".exe").is_err());
    }

    /// 找的目录：PATH 在前、兜底在后，重复的去掉，空的和相对的丢掉。
    ///
    /// 顺序是有意义的：PATH 上的是用户自己配的，他改过 PATH 说明他想让那个赢。
    #[test]
    fn search_order_is_path_then_fallbacks_without_duplicates() {
        let path = std::env::join_paths([r"C:\a", r"C:\b", r"C:\a"]).unwrap();
        let fallbacks = vec![PathBuf::from(r"C:\b"), PathBuf::from(r"C:\fallback")];
        let dirs = dirs_from(Some(path.as_os_str()), &fallbacks);

        let got: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
        assert_eq!(got, vec![r"C:\a", r"C:\b", r"C:\fallback"]);
    }

    /// 空项在 Windows 上是「当前目录」，相对的项是「当前目录下的某处」——
    /// 两种都不能拿来找程序：位置取决于进程当时在哪儿，我们没法保证那是什么。
    #[test]
    fn empty_and_relative_path_entries_are_dropped() {
        let path = std::env::join_paths([r"C:\a", "", "bin", r".\tools"]).unwrap();
        let dirs = dirs_from(Some(path.as_os_str()), &[]);

        let got: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
        assert_eq!(got, vec![r"C:\a"], "空的和相对的都得丢掉：{got:?}");
    }

    /// 大小写不同的同一个目录只算一个（Windows 的文件系统不区分大小写）。
    #[test]
    fn the_same_directory_in_two_casings_counts_once() {
        let path = std::env::join_paths([r"C:\Windows", r"c:\windows\"]).unwrap();
        let dirs = dirs_from(Some(path.as_os_str()), &[]);
        assert_eq!(dirs.len(), 1, "同一个目录被当成两个了：{dirs:?}");
    }

    /// **工作目录里的位置一律不找**。
    ///
    /// 工作目录是 AI 写得进东西的地方：PATH 上只要有一条落在那儿，它就能自己造一个
    /// `cargo.exe`，于是「跑 cargo」跑起来的是它刚写下的那个。这和 `launcher` 那道
    /// 「开始菜单里有没有一条落在工作目录里」是同一个形状。
    #[test]
    fn a_search_directory_inside_the_workspace_is_dropped() {
        let inside = TempDir::new("inside");
        let outside = TempDir::new("outside");
        let ws = Workspace::new(inside.path()).expect("临时目录总是个好工作目录");

        // 两个目录都得**真的存在**：`looks_inside` 规范不了就返回 true（当成在里面），
        // 于是不存在的那个也会被丢掉——那样这条测试就测不出「只丢在里面的那个」。
        let dirs = usable_dirs(
            vec![inside.path().to_path_buf(), outside.path().to_path_buf()],
            &ws,
        );

        assert_eq!(
            dirs,
            vec![outside.path().to_path_buf()],
            "工作目录里的那条必须被丢掉，外面那条要留着"
        );
    }

    /// PATH 是空的时候不该炸——只是「没地方找」，那要能说清（见 `note`）。
    ///
    /// 顺带钉住那份说明**两种空法都说到了**：PATH 没设，和 PATH 上只有相对路径——
    /// 后者如果只说「PATH 是空的」，用户去系统设置里看会看到一条明明有内容的 PATH，
    /// 然后以为是我们坏了。
    #[test]
    fn an_empty_path_is_not_a_crash() {
        let dirs = dirs_from(None, &[]);
        assert!(dirs.is_empty());
        let note = Searched { dirs }.note("cargo");
        assert!(note.contains("PATH 是空的"), "{note}");
        assert!(note.contains("相对路径"), "另一种空法也得说到：{note}");
    }
}
