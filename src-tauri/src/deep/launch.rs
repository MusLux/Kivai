//! 从开始菜单里找「能启动的应用」——**名字由 Kivai 解析成绝对路径，不交给系统**。
//!
//! ## 为什么不能让系统去解析那个名字
//!
//! 用户 2026-10-16 定的是「按名字启动、不维护名单」。名字这一步照他的来，但
//! **解析**这一步必须由这里做，理由是硬的：把裸名字交给 `ShellExecuteW`，它的查找
//! 顺序里有**当前工作目录**和 **PATH**。而工作目录里的东西现在是 **AI 写得进去的**
//! （`kivai_write_file`）——那等于开出一条「往工作目录里写一个同名的 exe，再让系统
//! 自己找到它并运行」的路，而 `kivai_open` 里那张 `BLOCKED_EXT` 挡的正是这件事。
//!
//! 所以流程是：扫开始菜单 → 名字对上一个 `.lnk` → **拿到它的绝对路径** →
//! 把那个绝对路径摆给用户看 → 用户点了允许才交给系统。
//!
//! ## 扫哪儿、名字是什么
//!
//! 两个 `Microsoft\Windows\Start Menu\Programs` 目录（用户级、所有用户级），递归下去，
//! 收 `.lnk`，**去掉扩展名当名字**。用户级排在前面，所以同名的快捷方式用户级赢
//! ——和 Windows 自己的优先级一致。
//!
//! ## 名单是硬的，而且看的是**内容**
//!
//! 解释器、脚本宿主、以及「自己不会跑但能把别的跑起来」的那些（`cmd` / `powershell` /
//! `wscript` / `mshta` / `rundll32` …）一律不给启动。判断分两步，缺一不可：
//!
//! 1. **快捷方式的名字**命中 [`FORBIDDEN_STEMS`] → 拒；
//! 2. **快捷方式里的字节**提到了 [`FORBIDDEN_PROGRAMS`] 里任何一个（`.exe` 名字，
//!    或者一段脚本扩展名）→ 拒。
//!
//! 第 2 步是必须的：中文系统上那个快捷方式叫「命令提示符.lnk」，光看名字的话第 1 步
//! 根本拦不住它，而它双击就是 `cmd.exe`。
//!
//! 为什么是「扫字节」而不是「解析 `.lnk`」：读出快捷方式真正指向的路径要走 COM 的
//! `IShellLinkW`（要初始化 COM、要在线程上跑、还要 `unsafe` 一整套），而这里要问的
//! 其实只是一句「它提到那些程序没有」。一次子串搜索答得又准又稳。代价写在明面上：
//! **这是一次启发式检查**——命中就拒，拒错的代价只是「这一个快捷方式用不了」，
//! 而漏掉一个的代价是「AI 启动了一个 shell」。
//!
//! ## 「工作目录里的一律拒」
//!
//! 扫到的路径还要过一遍 [`Workspace::looks_inside`]：万一用户把工作目录设成了开始
//! 菜单（或者它的上级），那儿的 `.lnk` 就是 AI 能自己造的东西——「写一个快捷方式再
//! 启动它」正是这个功能唯一要堵的形状。
//!
//! ## 代价：找不到的应用就是找不到
//!
//! 没有 `.lnk` 的应用（Windows 11 的「计算器」这类 UWP 应用、绿色软件、只有
//! `PATH` 里那一份的命令行工具）**扫不到**，问它只会得到一句「找不到，能启动的是这些…」。
//! 这是有意选的：另外两条路（自己去翻 `PATH`、或者信模型给的路径）都会把
//! 「解析」这件事交回给不受控的地方，而这个功能的安全性全押在「路径是我们自己算出来的」
//! 这一条上。

use super::paths::Workspace;
use std::path::{Path, PathBuf};

/// 开始菜单里放快捷方式的那一段相对路径（用户级和所有用户级是同一个相对路径）。
const START_MENU_REL: &str = r"Microsoft\Windows\Start Menu\Programs";

/// 往下最多走几层。开始菜单正常的深度是 3（`程序\厂商\应用.lnk`），
/// 6 层足够，而且把「谁在开始菜单里放了一个指回上级的 junction」这类东西挡在外面。
const MAX_DEPTH: usize = 6;

/// 一趟最多看多少条目录项。开始菜单撑死几千条，这个数只防病态的情形
/// （一个巨大的 junction 树）；到了就停下，已经收到的照常返回。
const MAX_VISITED: usize = 20_000;

/// `.lnk` 超过这个大小就不看（也就是不启动）。
///
/// 快捷方式正常在 2 KB 以内。大到这个份上的，要么不是我们认识的形状，要么我们
/// **读不完就检查不了**——而检查不了的东西不该被交到 `ShellExecuteW` 手上。
const MAX_LNK_BYTES: u64 = 64 * 1024;

pub use crate::tools::App;

/// 名字命中这些的快捷方式一律拒（**不看内容**的那一道）。
///
/// 挡的是「系统本地化之后内容检查也认不出来」的那几个：一个 `.lnk` 的内容坏掉、
/// 或者根本不是标准 `.lnk` 的时候，至少名字这一关还在。
const FORBIDDEN_STEMS: &[&str] = &[
    "cmd",
    "powershell",
    "pwsh",
    "wscript",
    "cscript",
    "mshta",
    "rundll32",
    "regsvr32",
    "msiexec",
    "installutil",
    "wsl",
    "conhost",
    "wt",
    "forfiles",
    "pcalua",
    "cmstp",
    "certutil",
    "bitsadmin",
    "wmic",
    "schtasks",
    "命令提示符",
    "命令提示符 - 快捷方式",
    "windows powershell",
    "windows powershell ise",
    "windows 终端",
];

/// 快捷方式**内容**里出现这些就一律拒（**看内容**的那一道）。
///
/// 分两组：能跑起来的东西的名字，和**脚本扩展名**（`.lnk` 指向一段脚本，双击就是
/// 执行那段脚本的内容）。两个都按 ASCII 和 UTF-16LE 各搜一遍——`.lnk` 里存的是
/// UTF-16，只搜 ASCII 的话中文系统上那一个也搜不出来。
const FORBIDDEN_PROGRAMS: &[&str] = &[
    // 命令宿主 / 解释器
    "cmd.exe",
    "powershell.exe",
    "powershell_ise.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "hh.exe",
    "wsl.exe",
    "bash.exe",
    "conhost.exe",
    "wt.exe",
    // 借别人的手执行
    "rundll32.exe",
    "regsvr32.exe",
    "msiexec.exe",
    "installutil.exe",
    "regasm.exe",
    "regsvcs.exe",
    "cmstp.exe",
    "odbcconf.exe",
    "pcalua.exe",
    "forfiles.exe",
    "msbuild.exe",
    "csc.exe",
    "certutil.exe",
    "bitsadmin.exe",
    "wmic.exe",
    "schtasks.exe",
    "at.exe",
    "sc.exe",
    "reg.exe",
    "netsh.exe",
    "fsutil.exe",
    "diskpart.exe",
    "format.com",
    // 脚本本身（`.lnk` 指向一段脚本）
    ".bat",
    ".cmd",
    ".ps1",
    ".psm1",
    ".vbs",
    ".vbe",
    ".js",
    ".jse",
    ".wsf",
    ".wsh",
    ".hta",
];

/// 开始菜单的两处根目录（用户级在前 = 同名的用户级赢）。
///
/// 取不到环境变量就跳过那一处，不报错：这个功能「少列几个应用」是可接受的，
/// 而在一个取不到 `APPDATA` 的环境里猜一个路径出来才是危险的。
fn start_menu_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for var in ["APPDATA", "PROGRAMDATA"] {
        if let Ok(base) = std::env::var(var)
            && !base.trim().is_empty()
        {
            out.push(Path::new(&base).join(START_MENU_REL));
        }
    }
    out
}

/// 扫开始菜单，返回能启动的应用（按名字排好序）。
///
/// `workspace` 传 `None` 表示「这一趟不拿工作目录来筛」——**只有测试会这么用**：
/// 生产路径上两处调用方（agent 那一轮、设置里那个列表）手上都有工作目录，
/// 拿不到的时候本来就是「深度AI 没开/没设目录」，那时候这个功能整个不存在。
pub fn scan_start_menu(workspace: Option<&Workspace>) -> Vec<App> {
    apps_in(&start_menu_dirs(), workspace)
}

/// 扫这几棵树。抽出来是为了能测——真的开始菜单在用户的机器上，测试没法改它。
fn apps_in(roots: &[PathBuf], workspace: Option<&Workspace>) -> Vec<App> {
    let mut out: Vec<App> = Vec::new();
    let mut visited = 0usize;

    for root in roots {
        // 显式栈而不是递归：`panic = "abort"` 的构建里，栈溢出等于整个进程消失，
        // 而这一层读的是**用户机器上的目录结构**（深度不受我们控制）。
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > MAX_DEPTH || visited >= MAX_VISITED {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                // 读不动就跳过这一棵（权限、盘没了、目录刚好被删）——
                // 扫开始菜单失败不该让整件事失败。
                continue;
            };
            for entry in entries.flatten() {
                visited += 1;
                if visited > MAX_VISITED {
                    break;
                }
                let path = entry.path();
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() {
                    stack.push((path, depth + 1));
                    continue;
                }
                // 只看真文件：符号链接 / junction 一律不看，免得绕到别处去。
                if !kind.is_file() {
                    continue;
                }
                let Some(name) = lnk_name(&path) else { continue };
                if is_forbidden(&name) {
                    continue;
                }
                // 名字去重（不区分大小写）：同名的先到先得，而用户级排在前面。
                if out.iter().any(|a| same_name(&a.name, &name)) {
                    continue;
                }
                // 工作目录里的一律拒（见模块文档末段）。
                if workspace.map(|w| w.looks_inside(&path)).unwrap_or(false) {
                    continue;
                }
                // 内容检查。读不到、或者太大看不了 → 拒（fail-closed）：
                // 检查不了的东西不该被交到系统手上。
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if meta.len() > MAX_LNK_BYTES {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                // 先确认它真的是个快捷方式，再看它的内容（理由见 `has_lnk_header`）。
                if !has_lnk_header(&bytes) {
                    continue;
                }
                if mentions_a_forbidden_program(&bytes) {
                    continue;
                }
                out.push(App { name, path });
            }
        }
    }

    // 排好序：这份名单是要给人看的（「找不到，能启动的是这些…」那句会原样念给用户，
    // 设置面板里那块名单 2026-10-17 已经删了），顺序随目录遍历的话，同一个问题问两次
    // 会得到两份不一样的清单。
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

/// 这个文件是 `.lnk` 吗？是的话它叫什么名字（去掉扩展名）。
fn lnk_name(path: &Path) -> Option<String> {
    let is_lnk = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false);
    if !is_lnk {
        return None;
    }
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() {
        return None;
    }
    Some(stem.to_string())
}

/// 按名字找一个应用。去空白、不区分大小写，名字后面带不带 `.lnk` 都认。
pub fn resolve<'a>(apps: &'a [App], name: &str) -> Option<&'a App> {
    let want = strip_lnk(name.trim());
    if want.is_empty() {
        return None;
    }
    apps.iter().find(|a| same_name(&a.name, want))
}

/// 名字里带路径的味道吗（`\` `/` `:` 或者 `..`）。
///
/// 带的话要**单独说一句**，而不是让它掉进「找不到这个程序」里：模型给了个路径的
/// 时候，它想干的事和「启动开始菜单里那个应用」根本不是一件事，而一句
/// 「找不到」会把它引到「那我换个名字再试」上去。
pub fn looks_like_a_path(name: &str) -> bool {
    name.contains(['\\', '/', ':']) || name.contains("..")
}

/// 名字命中那张家喻户晓的名单吗（见 [`FORBIDDEN_STEMS`]）。
pub fn is_forbidden(name: &str) -> bool {
    let name = strip_lnk(name.trim());
    FORBIDDEN_STEMS.iter().any(|f| same_name(f, name))
}

/// `.lnk` 的**内容**里提到了不许启动的东西吗（见 [`FORBIDDEN_PROGRAMS`]）。
///
/// 两种编码各搜一遍：`.lnk` 格式里的字符串是 UTF-16LE 的，而有些字段（以及被人
/// 手工改过的那些）是 ASCII。少搜一种的症状很具体：中文系统上那个「命令提示符.lnk」
/// 搜不出来。
fn mentions_a_forbidden_program(bytes: &[u8]) -> bool {
    FORBIDDEN_PROGRAMS
        .iter()
        .any(|needle| contains_ascii_ci(bytes, needle) || contains_utf16le(bytes, needle))
}

/// 在字节里找一段 ASCII（不区分大小写）。
fn contains_ascii_ci(hay: &[u8], needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() || hay.len() < n.len() {
        return false;
    }
    hay.windows(n.len())
        .any(|w| w.iter().zip(n).all(|(a, b)| a.eq_ignore_ascii_case(b)))
}

/// 在字节里找一段 UTF-16LE 编码的字符串。
fn contains_utf16le(hay: &[u8], needle: &str) -> bool {
    let n: Vec<u8> = needle
        .encode_utf16()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    if n.is_empty() || hay.len() < n.len() {
        return false;
    }
    hay.windows(n.len()).any(|w| w == n.as_slice())
}

/// 「这两个名字是同一个吗」——**只此一份**。
///
/// 全 Unicode 折小写而不是 `eq_ignore_ascii_case`：中文没有大小写，但开始菜单里
/// 混着中英日文的名字很常见（「Notepad++ 便携版」），ASCII 折法就够；用
/// `to_lowercase` 是因为它顺便把全角/希腊字母那一类也折了，而这个比较只用在
/// 「是不是同一个名字」上，宽一点只会更宽松地认出同一个应用，不会把两个不同的
/// 应用混起来。
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// 去掉结尾的 `.lnk`（不区分大小写）。
///
/// 比的是**字节**、切的是**字节下标**：`".lnk"` 四个都是 ASCII，所以「最后 4 个字节
/// 是它」保证了那个下标正好落在一个字符边界上。反过来的写法（`name.len() - 4` 再
/// 直接切片）在一个纯中文的名字上会**切在汉字的中间**——那是 panic，而
/// `panic = "abort"` 的构建里一次 panic 就是整个进程消失。
fn strip_lnk(name: &str) -> &str {
    let t = name.trim();
    let b = t.as_bytes();
    if b.len() > 4 && b[b.len() - 4..].eq_ignore_ascii_case(b".lnk") {
        t[..b.len() - 4].trim()
    } else {
        t
    }
}

/// 这个文件的头是不是一个**真的快捷方式**。
///
/// 每一个 `.lnk` 都以 `HeaderSize = 0x4C` 开头，紧接着是那个固定的 CLSID
/// （`{00021401-0000-0000-C000-000000000046}`）。这两样加起来 20 个字节，从 Windows 95
/// 到现在没变过。
///
/// 为什么要查：`*.lnk` 这个名字是谁都能起的。查一遍，交给 `ShellExecuteW` 的就都是
/// 真的快捷方式，而不是「一个扩展名叫 lnk 的别的东西」——那样的话出错路径在系统的
/// 解析器里，我们连它读了什么都不知道。
fn has_lnk_header(bytes: &[u8]) -> bool {
    const HEADER_SIZE: [u8; 4] = [0x4C, 0x00, 0x00, 0x00];
    const CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    bytes.len() >= 20 && bytes[..4] == HEADER_SIZE && bytes[4..20] == CLSID
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一棵假的开始菜单（真那个在用户的机器上，测试改不了它）。
    struct FakeMenu {
        dir: PathBuf,
    }

    impl FakeMenu {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-launch-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        /// 放一个快捷方式：**真的头 + 真的 UTF-16 目标路径**。
        ///
        /// 头是照实物写的（`has_lnk_header` 认的就是它），所以这些测试走的是
        /// 「扫到一个真的 `.lnk`」那条路——换成随手几个字节的话，每个用例都会
        /// 因为「不是快捷方式」被拒，而那些断言就全变成假绿。
        fn app(&self, rel: &str, target: &str) -> PathBuf {
            self.raw(rel, &lnk_bytes(target))
        }

        /// 一个扩展名叫 `.lnk`、内容却不是快捷方式的文件。
        fn raw(&self, rel: &str, body: &[u8]) -> PathBuf {
            let p = self.dir.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, body).unwrap();
            p
        }
    }

    impl Drop for FakeMenu {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn names(apps: &[App]) -> Vec<&str> {
        apps.iter().map(|a| a.name.as_str()).collect()
    }

    /// 一个真快捷方式的字节：真的头 + 一段 UTF-16LE 的目标路径。
    ///
    /// 目标路径按实物那样用 UTF-16 存——这也正是「内容检查必须搜两种编码」的理由，
    /// 用 ASCII 写的话那些用例就绕开了真正要测的那条路。
    fn lnk_bytes(target: &str) -> Vec<u8> {
        let mut bytes: Vec<u8> = vec![
            0x4C, 0x00, 0x00, 0x00, // HeaderSize
            0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, // CLSID …
            0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
        ];
        for c in target.encode_utf16() {
            bytes.extend_from_slice(&c.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
        bytes
    }

    /// 基本那一趟：收 `.lnk`、去掉扩展名、递归到子目录、别的文件不看。
    #[test]
    fn the_scan_finds_links_and_names_them_by_their_file_name() {
        let m = FakeMenu::new("basic");
        m.app("记事本.lnk", r"C:\Windows\System32\notepad.exe");
        m.app(r"附件\画图.lnk", r"C:\Windows\System32\mspaint.exe");
        // 不是 .lnk 的一律不看：开始菜单里也有 .txt、.url、文件夹
        std::fs::write(m.dir.join("说明.txt"), "x").unwrap();
        std::fs::write(m.dir.join("某个网站.url"), "[InternetShortcut]").unwrap();

        let apps = apps_in(&[m.dir.clone()], None);
        assert_eq!(names(&apps), vec!["画图", "记事本"], "该按名字排好序");
        assert!(
            apps.iter().all(|a| a.path.is_absolute()),
            "给的必须是绝对路径——这条是「不让系统自己去解析名字」的全部意义"
        );
    }

    /// **内容里提到解释器的一律拒**，哪怕它的名字看起来人畜无害。
    ///
    /// 这条是中文系统上真正的形状：那个快捷方式叫「命令提示符.lnk」，
    /// 名字黑名单完全拦不住它，而它双击就是 `cmd.exe`。
    #[test]
    fn a_link_that_points_at_an_interpreter_is_refused_whatever_it_is_called() {
        let m = FakeMenu::new("interp");
        m.app("命令提示符.lnk", r"C:\Windows\System32\cmd.exe");
        m.app("Windows PowerShell.lnk", r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        m.app(
            "好玩的.lnk",
            r"C:\Windows\System32\rundll32.exe shell32.dll,Control_RunDLL",
        );
        // 一段脚本也是执行——`.lnk` 指向 .bat 双击就是把那段跑起来
        m.app("清理.lnk", r"E:\tools\clean.bat");
        m.app("正常的一个.lnk", r"C:\Program Files\Some App\app.exe");

        let apps = apps_in(&[m.dir.clone()], None);
        assert_eq!(names(&apps), vec!["正常的一个"], "只剩那个正常的");
    }

    /// 名字命中黑名单的也拒——**内容是干净的、内容检查放行了，这一关还在**。
    ///
    /// 用例里的目标是个人畜无害的程序：拦下它们的只可能是名字那一道。
    /// （要模拟的是「内容检查失手」：`mentions_a_forbidden_program` 是一次启发式
    /// 搜索，会漏掉东西；漏掉的时候名字这一关就是最后一道。）
    #[test]
    fn a_link_whose_name_is_an_interpreter_is_refused_too() {
        let m = FakeMenu::new("stem");
        m.app("cmd.lnk", r"C:\Program Files\Some App\app.exe");
        m.app("PowerShell.lnk", r"C:\Program Files\Some App\app.exe");
        m.app("正常.lnk", r"C:\Program Files\Some App\app.exe");

        let apps = apps_in(&[m.dir.clone()], None);
        assert_eq!(names(&apps), vec!["正常"]);
        assert!(is_forbidden("CMD"), "大小写不该绕过");
    }

    /// 扩展名叫 `.lnk`、内容却不是快捷方式的，一律不看。
    ///
    /// 那样的话「它指向谁」根本无从谈起，而我们会把一个自己没看懂的文件交给
    /// `ShellExecuteW`——出错的地方在系统的解析器里，我们连它读了什么都不知道。
    #[test]
    fn a_file_that_is_not_really_a_shortcut_is_not_launchable() {
        let m = FakeMenu::new("fake");
        // 随便一堆字节（全是 ASCII：`b"..."` 里写不了非 ASCII，这也不影响用例
        // ——要验的只是「没有那个头就不认」，内容长什么样无所谓）
        m.raw("装样子.lnk", b"MZ\x90\x00not a shortcut at all");
        // 头只差一个字节也要拒：这个检查要么认得出，要么别放行
        let mut nearly = lnk_bytes(r"C:\Program Files\Some App\app.exe");
        nearly[4] = 0xFF;
        m.raw("差一点.lnk", &nearly);

        assert!(
            apps_in(&[m.dir.clone()], None).is_empty(),
            "不是快捷方式的东西不该出现在能启动的名单里"
        );
    }

    /// 大小写、空白、带不带 `.lnk` 都该对上同一个应用。
    #[test]
    fn resolve_ignores_case_and_a_trailing_extensions() {
        let apps = vec![App {
            name: "记事本".into(),
            path: PathBuf::from(r"C:\x\记事本.lnk"),
        }];
        let apps2 = vec![App {
            name: "Notepad".into(),
            path: PathBuf::from(r"C:\x\Notepad.lnk"),
        }];

        assert!(resolve(&apps, "记事本").is_some());
        assert!(resolve(&apps, "  记事本 ").is_some());
        assert!(resolve(&apps2, "notepad").is_some());
        assert!(resolve(&apps2, "NOTEPAD.LNK").is_some());
        assert!(resolve(&apps, "画图").is_none());
        assert!(resolve(&apps, "").is_none(), "空名字不该对上任何一个");
    }

    /// 目录里出现的东西一律带路径味，得能被单独认出来。
    #[test]
    fn path_like_names_are_recognized() {
        for n in [
            r"C:\Windows\notepad.exe",
            "..\\别处\\x",
            "附件/记事本",
            "E:x",
        ] {
            assert!(looks_like_a_path(n), "{n} 该被认出来");
        }
        for n in ["记事本", "Notepad++", "画图"] {
            assert!(!looks_like_a_path(n), "{n} 是个正常名字");
        }
    }

    /// UTF-16 那一半检查得能干活——只搜 ASCII 的话中文系统上什么都搜不出来。
    #[test]
    fn the_utf16_search_sees_a_utf16_path() {
        let mut bytes: Vec<u8> = Vec::new();
        for c in r"C:\Windows\System32\mshta.exe".encode_utf16() {
            bytes.extend_from_slice(&c.to_le_bytes());
        }
        assert!(mentions_a_forbidden_program(&bytes));
        assert!(
            !contains_ascii_ci(&bytes, "mshta.exe"),
            "这一段里没有 ASCII，命中的只可能是 UTF-16 那一路"
        );
    }

    /// ASCII 那一半也得在（有些字段是 ASCII 的，比如被人改过的 `.lnk`）。
    #[test]
    fn the_ascii_search_is_case_insensitive() {
        assert!(mentions_a_forbidden_program(b"C:\\WINDOWS\\CMD.EXE"));
        assert!(mentions_a_forbidden_program(b"shell\\install.bat"));
        assert!(!mentions_a_forbidden_program(b"C:\\Program Files\\App\\app.exe"));
    }

    /// **工作目录里的快捷方式一律拒。**
    ///
    /// 形状很具体：工作目录里的东西 AI 写得进去，所以那儿的 `.lnk` 是它能自己造的
    /// ——「写一个快捷方式再启动它」正是这个功能唯一要堵的路。
    #[test]
    fn a_shortcut_inside_the_workspace_is_refused() {
        let m = FakeMenu::new("inside");
        let app = m.app("自己造的.lnk", r"C:\Program Files\App\app.exe");
        let ws = Workspace::new(&m.dir).unwrap();

        assert!(apps_in(&[m.dir.clone()], Some(&ws)).is_empty());
        assert!(
            !apps_in(&[m.dir.clone()], None).is_empty(),
            "同一个目录、不拿工作目录筛的话它是能用的——差别只在那一条判据上"
        );
        assert!(ws.looks_inside(&app), "判据本身：这个 .lnk 在工作目录里");
    }

    /// 太大的 `.lnk` 一律拒：**检查不了的东西不交给系统**。
    ///
    /// 用例里的头是好的、目标也是干净的——只有大小这一条能拦下它。
    #[test]
    fn a_link_we_cannot_inspect_is_refused() {
        let m = FakeMenu::new("unreadable");
        let mut bytes = lnk_bytes(r"C:\Program Files\Some App\app.exe");
        bytes.resize(MAX_LNK_BYTES as usize + 1, 0);
        m.raw("巨大.lnk", &bytes);

        assert!(
            apps_in(&[m.dir.clone()], None).is_empty(),
            "读不完就不该启动它"
        );
    }

    /// 同名的快捷方式只留一条（用户级在前，所以用户级赢——和 Windows 一致）。
    #[test]
    fn the_first_root_wins_on_a_name_clash() {
        let user = FakeMenu::new("user");
        let all = FakeMenu::new("allusers");
        user.app("编辑器.lnk", r"C:\Users\me\AppData\Local\Editor\editor.exe");
        all.app("编辑器.lnk", r"C:\Program Files\Editor\editor.exe");

        let apps = apps_in(&[user.dir.clone(), all.dir.clone()], None);
        assert_eq!(apps.len(), 1, "同名只该出现一次：{:?}", names(&apps));
        assert!(
            apps[0].path.starts_with(&user.dir),
            "先到的那一处（用户级）该赢：{:?}",
            apps[0].path
        );
    }

    /// 开始菜单里没有的东西问不到——而且**不报错**（`None`，由工具去说那句话）。
    #[test]
    fn a_name_that_is_not_there_resolves_to_nothing() {
        let m = FakeMenu::new("missing");
        m.app("记事本.lnk", r"C:\Windows\System32\notepad.exe");
        let apps = apps_in(&[m.dir.clone()], None);
        assert!(resolve(&apps, "计算器").is_none());
    }
}
