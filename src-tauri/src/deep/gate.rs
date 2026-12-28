//! 这一轮到底能不能动用户电脑——**唯一的门禁**。
//!
//! ## 2026-10-28：工作目录和本机工具属于基础功能
//!
//! 用户把工作目录连同「看、读、写、搜、启动、跑命令、操作界面」这一整套从深度AI
//! 挪进了基础功能。它们现在只由**工作目录**决定，不再看深度AI 总开关：
//!
//! 1. 没设过工作目录 → [`Access::NoWorkspace`]。
//! 2. 设过、但现在打不开 → [`Access::Broken`]。**带着那个原始路径**：要提示用户的
//!    时候得点名是哪一个，不然他只能去设置里瞎试。
//! 3. 目录能用 → [`Access::Ready`]。只有这一档带本机工具。
//! 4. 例外：[`Access::Off`] 只剩**项目会话**在用——项目仍归深度AI，开关关着时连
//!    项目目录都不读。未分组会话永远不会因为开关关着而拿不到工具。
//!
//! 所以这个模块现在回答的是两个问题的并集：「工作目录能不能用」（基础）和
//! 「项目会话的深度AI 开没开」（深度）。两者撞在一起时，项目优先——项目目录是
//! 深度AI 的内容，开关关着就不能借基础功能的壳把它放出来。
//!
//! ## 为什么要有这个枚举
//!
//! 在这之前，「有没有工具」是**每个调用方各自**从 `settings::workspace` 推一遍：
//! `agent` 那边一句 `workspace.map(|_| registry::specs())`，`prompt` 那边又一次
//! `match`，命令层再一次。三处推的是同一件事——于是它们可以不一致，而 2026-10-16
//! 实测撞到的正是这种不一致：关于「这台电脑」那段提示词里有「你能列目录、读文件」，
//! 后面又跟着一句「这一轮没有设置工作目录，所以你一个文件工具也用不了」。**同一段
//! 提示词里两句互相打脸**，弱模型只记住前一句，于是它反过来问用户要路径
//! （实测原话在 [`super::prompt`] 里那份实测记录旁边）。
//!
//! 现在这几处读的是同一个值：本地工具在不在是 [`Access::tools_sent`]，提示词那一段按
//! [`Access`] 的分支拼（[`super::prompt::inject`]），出问题时给用户的话从
//! [`Access::notice`] 出。想说不到一块儿去，得先把它们改回成几处各自判断——那是个
//! 显眼的改动，不是一次疏忽。
//!
//! ## 基础那条路上也有一个「没有工具」
//!
//! 前端只在**既没有深度AI、也没有可用工作目录**时才走基础对话。那时用户要求动他电脑，
//! 那句话在 [`super::off_reply`]。两处的措辞刻意**各写一遍**（那边是「这一轮没带
//! 本机工具」，这边是「工作目录没设/打不开」），但有一条规矩两边都必须有：
//! **不许反过来让用户把路径打给你**。那条规矩是实测来的，不是措辞偏好——
//! 见 [`Access::notice`]。

use super::paths::{self, Workspace};
use super::settings;
use crate::error::Result;
use rusqlite::Connection;
use std::path::Path;

/// 没有可用工作目录时的分组哨兵。
///
/// 所有这类会话同属一组：它们本来就不会同时改同一批文件，但「没有目录」不等于
/// 「随便并行」——用户 2026-11-15 定的口径是未分组会话按同一个全局目录算，
/// 没设目录时也只能归到一个桶里，绝不能退回会话 id（那就成了每条会话一组）。
pub const NO_WORKSPACE_GROUP: &str = "__no_workspace__";

/// 一轮的分组键：**有效工作目录**，没有就 [`NO_WORKSPACE_GROUP`]。
///
/// 只看 [`Access::Ready`] 的根：未分组会话用的是设置里的全局目录，项目会话用的是
/// 项目目录——两者落在同一个目录时必须是同一个 key，否则「同一目录不并行」会漏。
pub fn group_key(access: &Access) -> String {
    match access {
        Access::Ready(ws) => format!("dir:{}", paths::display(ws.root())),
        _ => NO_WORKSPACE_GROUP.to_string(),
    }
}

/// 坏掉的那个工作目录是从哪儿来的。
///
/// 只影响**措辞**：设置里的目录坏了，让用户去「设置 → 通用设置」重选；项目目录坏了，
/// 得让用户去项目行的 `···` 里「修改目录」。指错地方，用户只会对着一个动不了的
/// 设置页发愣。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSource {
    Setting,
    Project,
}

/// 这一轮能不能动用户电脑。判别顺序见模块文档——**顺序本身就是规则**。
///
/// `Debug` 是为了测试里断言用（`Workspace` 自己实现了 `Debug`）。
#[derive(Debug, Clone)]
pub enum Access {
    /// **项目会话 + 深度AI 关着**。项目仍归深度AI，这时不带任何工具，连项目目录
    /// 都不读。未分组会话不会走到这一档——工作目录已经是基础功能了。
    Off,
    /// 没有可用的工作目录：未分组会话没设过全局目录。
    NoWorkspace,
    /// 有目录，但那个目录现在打不开（盘符不在、目录被删或改名、权限没了）。
    /// 带着原始路径，以及「它是设置里的还是项目里的」。
    Broken {
        path: String,
        source: WorkspaceSource,
    },
    /// 工作目录可用——**只有这一档有本机工具**。
    Ready(Workspace),
}

/// 按固定顺序问一遍。**这是唯一的判断点**。
///
/// 收 `&Connection` 和 [`super::enabled`] 同一个理由：工具层、命令层都要问，
/// 不该把它们都绑到 `AppState` 上。
///
/// `session_id` 是**这一轮要发消息的会话**：挂在项目下就用项目目录，未分组才回落
/// 到设置里的全局目录。传 `None` 表示问「设置面板该显示什么」——那里只关心全局
/// 工作目录，项目不参与（所以设置面板永远不会看到 [`Access::Off`]）。
pub fn check(conn: &Connection, session_id: Option<&str>) -> Result<Access> {
    // ① 项目会话仍归深度AI：开关关着就到此为止。这里只问「挂没挂项目」，不读
    //    项目名字/目录——那同样是深度AI 的内容。未分组会话直接往下走，工作目录
    //    是基础功能，不看开关。
    let project_dir = match session_id {
        Some(sid) => {
            if !super::project::is_under_project(conn, sid)? {
                None
            } else if !super::enabled(conn) {
                return Ok(Access::Off);
            } else {
                super::project::dir_for_session(conn, sid)?
            }
        }
        None => None,
    };
    // ② 有效目录从哪来。项目会话**只认项目目录**：项目目录坏了就是 Broken，
    //    绝不回落到全局目录——那会把权限放大到用户没选的范围。
    let (raw, source) = match project_dir {
        Some(p) => (p, WorkspaceSource::Project),
        // ③ 未分组会话：没设过是一种**正常状态**，不是错误。
        None => match settings::workspace_raw(conn) {
            Some(p) => (p, WorkspaceSource::Setting),
            None => return Ok(Access::NoWorkspace),
        },
    };

    // ④ 那个目录现在还在不在（这一步会去碰文件系统）。
    //    打不开就把**原始路径**带出去：要告诉用户时得点名是哪一个。
    match Workspace::new(Path::new(&raw)) {
        Ok(ws) => Ok(Access::Ready(ws)),
        Err(_) => Ok(Access::Broken { path: raw, source }),
    }
}

impl Access {
    /// 可用的工作目录。别的三档都是 `None`（**不是 `None` 就当没有**，别去猜路径）。
    pub fn workspace(&self) -> Option<&Workspace> {
        match self {
            Access::Ready(ws) => Some(ws),
            _ => None,
        }
    }

    /// 这一轮带不带**完整的本机工具组**出去。
    ///
    /// 注意它不是「这一轮有没有任何工具」：没有工作目录时 `ToolSet` 里仍可能有
    /// MCP/联网工具，深度AI 开着时还会有那个只读附件的瘦 `kivai_read_file`
    /// （见 `deep::registry::ToolSet::with_attachment_read`）。命令层判断
    /// 「这一轮到底发没发工具」用的是 `!toolset.is_empty()`，不是这个。
    ///
    /// 认「这个模型不支持工具调用」之前必须先问它：没带工具出去的那一轮里，正文里
    /// 出现工具痕迹只能说明**模型在编**，推不出它不会调（见 [`super::commands`] 里
    /// `reply_note` 的分支）。这里问错一次，后果是把一个正常工作的模型记进那份
    /// 「用不上工具调用的模型」名单——而那个名单用户在界面上删不掉。
    pub fn tools_sent(&self) -> bool {
        matches!(self, Access::Ready(_))
    }

    /// 出问题了、而且**用户这一句是在要求动他的电脑**时，该添在回复末尾的那句话。
    ///
    /// - `Ready` 没有问题可报；`Off` 也返回 `None`——项目会话走不到深度那条命令
    ///   （开关关着时 `send_message_deep` 一开始就拒了），而基础那条路的指路话
    ///   由 [`super::off_reply`] 自己出。
    /// - 返回的是**话本身**。「要不要添」由调用方判（句子里有没有要求在动电脑、
    ///   这一轮模型有没有编出工具痕迹）——那是另一件事，写在 `commands::reply_note`。
    #[cfg(test)]
    pub fn notice(&self) -> Option<String> {
        // 生产路径上调用方手里总有真实的工具数量（`ToolSet::mcp_count()` /
        // `web_count()`），所以只用得到下面那个。这个无参版本是测试的简写。
        self.notice_with_tools(0, 0)
    }

    /// 和 [`Access::notice`] 一样，但知道这一轮接上了几个 MCP 工具、
    /// 几个联网工具。
    ///
    /// 两类都和工作目录是**并列**的：没有工作目录时本机工具一个都没有，它们却
    /// 照常能用（全部 MCP 工具、联网）。这时候再说「这一轮我手里没有工具」就是
    /// 假话——用户会以为 AI 这一轮什么都做不了，而那条要动电脑的请求它其实能用
    /// 它们去办（联网至少能查到该去哪儿下载）。
    ///
    /// 传的是**数量**而不是 `bool`：调用方手里正好是 `ToolSet::mcp_count()` /
    /// `web_count()`，避免在调用点写 `> 0` 的判断（那就成了第二处判据）。
    pub fn notice_with_tools(&self, mcp_tools: usize, web_tools: usize) -> Option<String> {
        let external = mcp_tools + web_tools;
        match self {
            Access::Off | Access::Ready(_) => None,
            Access::NoWorkspace if external > 0 => Some(no_workspace_external_hint(
                None,
                WorkspaceSource::Setting,
                mcp_tools,
                web_tools,
            )),
            Access::NoWorkspace => Some(NO_WORKSPACE_HINT.to_string()),
            Access::Broken { path, source } if external > 0 => {
                Some(no_workspace_external_hint(
                    Some(path),
                    *source,
                    mcp_tools,
                    web_tools,
                ))
            }
            Access::Broken { path, source } => Some(workspace_broken_hint(path, *source)),
        }
    }
}

/// 没设工作目录时那句话。
///
/// 和「目录打不开」分开写：用户要做的事不一样（一个是去设一个，一个是去**重新**选一个），
/// 合成一句「工作目录有问题」的话，他两边都得自己猜。
///
/// 「能做」那半句 2026-10-16 改过三次。先是「写和改还没做」——写工具做出来之后它成了
/// 假话；改成「写新文件（每次都要你点一下确认）；删和改还是不行」之后，覆盖也能写了
/// （写工具 B2），后半句又成了假话；同一天启动应用做出来（E），「能做」那一列又少一个
/// 工具。2026-10-17 跑命令做出来（第 ④ 步）之后它又少一个。终端（`kivai_shell`）
/// 做出来之后，「删除和改名还是不行」整句都不成立了：那件事能做，只是**只能走终端**，
/// 而且每一条终端命令都要用户点确认。所以现在否定那一侧只留启动工具自身的两条边界
/// （只给名字、开始菜单里没有的启动不了）——不说的话，用户会以为「它连我的计算器
/// 都启动不了，是不是坏了」。
///
/// 那句话的**意图**从头到尾没变——不许让用户以为「打开开关就能随便写」，更不能让他以为
/// 「AI 能自己随便写」。所以每次改的都是事实。
///
/// 2026-10-17 用户又放行了一类：**启动开始菜单里的成品应用不用确认**。他看见程序自己
/// 弹出来、而提示里写着「每次都要确认」时，会以为自己眼花了。
///
/// 2026-10-21 用户嫌确认框太多，按风险分了档（见 [`crate::tools::confirm::AskKind`]）：
/// **新建文件不问**；覆盖和修改合并成一次「本轮都允许所有文件改动」；终端按目录、
/// 界面按窗口各自给一次本轮放行；聚焦窗口不问。提示词必须跟着说清——只写
/// 「每次都要确认」现在是假话，用户会以为哪里出了 bug。
///
/// ⚠️ 现在有**三类**「不问就动手」：跑命令的只读白名单（git 看状态/改动/历史）、
/// 启动应用、新建文件。哪一类都得点名，少一处就是骗人。此外，点了
/// 「本轮都允许…」之后同类动作也不再问——提示里同样要点名。
const NO_WORKSPACE_HINT: &str = "（**这一轮我手里没有工具**：你还没在「设置 → 通用设置」里\
     指定工作目录，所以我看不到你的文件。指定之后我能看目录、读文件、搜文件、\
     写文件（新建直接写、**不弹确认框**；覆盖会先弹一下，覆盖之前会自动把旧内容\
     备份一份；覆盖和修改共用一次「本轮都允许所有文件改动」）、启动「开始菜单」里\
     有的程序（只给名字，**这一类不用确认、直接打开**），以及在工作目录里跑命令——\
     只有看 git 状态/改动/历史这几条只读的不用问（`cargo check` 会执行项目里的\
     构建脚本，**要确认**），其余每一条都**要你点一下确认**，而且那一下你还能选\
     「本轮都允许这个程序」。删除、改名、\
     装/卸程序、改系统设置这些也能做，但它们只能走终端——**每一条终端命令都会弹\
     确认框**，你点了才跑；同一个目录里点过「本轮都允许这个目录里的终端命令」之后，\
     这一轮不再问，而且终端能去工作目录以外的地方。也能操作正在运行的 Windows\
     应用：列窗口、列控件、等待、聚焦**不用确认**；点击、设值、发按键会弹确认框，\
     点过「本轮都允许操作这个窗口」之后，这一轮对同一个窗口不再问。\
     如果你问的其实不是文件本身，忽略这段就行。）";

/// 「设过、但那个目录现在打不开」时那句话。**点名叫出是哪一个**。
fn workspace_broken_hint(path: &str, source: WorkspaceSource) -> String {
    let (which, fix) = match source {
        WorkspaceSource::Setting => (
            "设置里那个工作目录",
            "去「设置 → 通用设置」重新选一个。",
        ),
        WorkspaceSource::Project => (
            "这个项目的工作目录",
            "去左边项目那一行点 `···` →「修改目录」重新选一个。",
        ),
    };
    format!(
        "（**这一轮我手里没有工具**：{which}（`{path}`）现在打不开——\
         盘符不在了、目录被删掉或改了名、或者没权限。{fix}\
         那个目录可用的日子里，我能看目录、读文件、搜文件、写文件（新建直接写、\
         **不弹确认框**；覆盖会先弹一下，覆盖之前会自动把旧内容备份一份；覆盖和修改\
         共用一次「本轮都允许所有文件改动」）、启动「开始菜单」里有的程序（只给名字，\
         **这一类不用确认、直接打开**），以及在工作目录里跑命令——只有看 git 状态/\
         改动/历史这几条只读的不用问（`cargo check` 会执行项目里的构建脚本，\
         **要确认**），其余每一条都**要你点一下确认**，\
         而且那一下你还能选「本轮都允许这个程序」。删除、改名、装/卸程序、改系统设置\
         这些也能做，但它们只能走终端——**每一条终端命令都会弹确认框**，你点了才跑；\
         同一个目录里点过「本轮都允许这个目录里的终端命令」之后，这一轮不再问，而且\
         终端能去工作目录以外的地方。也能操作正在运行的 Windows 应用：列窗口、列控件、\
         等待、聚焦**不用确认**；点击、设值、发按键会弹确认框，点过\
         「本轮都允许操作这个窗口」之后，这一轮对同一个窗口不再问。\
         如果你问的其实不是文件本身，忽略这段就行。）"
    )
}

/// 本地工具没有、但还有 MCP 工具 / 联网工具时那句话。
///
/// `path` 是 `None` 表示「没设过」，`Some` 表示「设过但打不开」——和上面两句
/// 同一个分法，只是这一档里不能再说「手里没有工具」。
///
/// 两类的确认规则不一样，所以分开说：联网不问；MCP 第一次问，既能本轮放行、
/// 也能持久放行。
fn no_workspace_external_hint(
    path: Option<&str>,
    source: WorkspaceSource,
    mcp_tools: usize,
    web_tools: usize,
) -> String {
    let why = match path {
        Some(p) => {
            let which = match source {
                WorkspaceSource::Setting => "设置里那个工作目录",
                WorkspaceSource::Project => "这个项目的工作目录",
            };
            format!(
                "{which}（`{p}`）现在打不开——盘符不在了、目录被删掉或改了名、或者没权限"
            )
        }
        None => "你还没在「设置 → 通用设置」里指定工作目录".to_string(),
    };
    let mut what = String::new();
    if web_tools > 0 {
        what.push_str(
            "联网还能用：我可以搜公开网页、读网页正文，不需要工作目录，\
             也不需要你点确认。但它只能看——查到官网/下载页之后，下载和安装\
             仍然做不到，那部分我会照实说。",
        );
    }
    if mcp_tools > 0 {
        if web_tools > 0 {
            what.push_str("另外，");
        }
        what.push_str(
            "这一轮接上的 MCP 工具照常能用——它们不归工作目录管，\
             但**默认第一次调用会先弹确认框**，点过「本轮都允许这个工具」或\
             「总是允许」之后就不再问。",
        );
    }
    format!(
        "（**这一轮本机的工具我用不了**：{why}，所以看不到你的文件。\
         不过{what}\
         如果你问的其实不是文件本身，忽略这段就行。）"
    )
}

#[cfg(test)]
mod tests {
    //! 一句话里有没有「要动用户电脑」的意思——**本模块故意不判**。
    //!
    //! 那条判据在前端（`src/lib/needsComputer.ts`），两条路（基础、深度）共用同一份，
    //! 由前端算好了当参数传进来。在这里再写一份就是两份判据，各自会走样。
    //! 本模块只回答「现在是什么状态」，不回答「该不该说」。

    use super::*;
    use std::path::PathBuf;

    /// 一个真的 SQLite 文件。内存库不行——`db::open` 是照文件开的。
    struct TempDb {
        dir: PathBuf,
        db: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-gate-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db: dir.join("kivai.db"),
                dir,
            }
        }
        fn conn(&self) -> Connection {
            crate::db::open(&self.db).unwrap()
        }
        /// 在临时目录下建一个真目录（`set_workspace` 会校验存在性）。
        fn dir_in(&self, rel: &str) -> PathBuf {
            let p = self.dir.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            p
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// **工作目录是基础功能**：深度AI 关着，未分组会话照样能拿到本机工具。
    ///
    /// 2026-10-28 用户把工作目录和本机工具从深度AI 挪进基础功能，这一条钉的就是
    /// 那次改动——再有人把 `if !enabled { Off }` 加回来，这里会先红。
    #[test]
    fn a_good_workspace_is_ready_while_deep_ai_is_off() {
        let t = TempDb::new("basic-workspace");
        let conn = t.conn();
        let real = t.dir_in("proj");
        settings::set_workspace(&conn, Some(&real.to_string_lossy())).unwrap();
        assert!(!settings::enabled_raw(&conn));

        let access = check(&conn, None).unwrap();
        assert!(access.tools_sent(), "开关关着不影响基础功能的文件工具：{access:?}");
        assert!(matches!(access, Access::Ready(_)), "{access:?}");
    }

    /// 项目会话仍归深度AI：开关关着就是 `Off`，哪怕项目目录完全可用。
    ///
    /// 项目和它的目录都是深度AI 的内容，不能借「工作目录属于基础功能」的壳
    /// 在开关关着的时候放出来。
    #[test]
    fn a_project_session_is_off_while_deep_ai_is_off() {
        let t = TempDb::new("project-off");
        let conn = t.conn();
        let project_dir = t.dir_in("project");
        let p = crate::deep::project::create(&conn, "项目", &project_dir.to_string_lossy()).unwrap();
        let s = crate::db::create_session(&conn, Some(&p.id), None, None).unwrap();

        assert!(!settings::enabled_raw(&conn));
        assert!(matches!(check(&conn, Some(&s.id)).unwrap(), Access::Off));

        settings::set_enabled(&conn, true).unwrap();
        assert!(matches!(check(&conn, Some(&s.id)).unwrap(), Access::Ready(_)));
    }

    /// **项目会话只认项目目录**：哪怕设置里还有一个完全可用的全局目录。
    ///
    /// 这条钉的是范围，不是优先级：项目目录坏了也不许回落到全局目录——那会把
    /// 用户选定的范围悄悄放大。未分组会话才用全局目录。
    #[test]
    fn a_project_session_uses_only_its_project_directory() {
        let t = TempDb::new("project-dir");
        let conn = t.conn();
        let global = t.dir_in("global");
        let project_dir = t.dir_in("project");
        settings::set_workspace(&conn, Some(&global.to_string_lossy())).unwrap();
        settings::set_enabled(&conn, true).unwrap();

        let p = crate::deep::project::create(&conn, "项目", &project_dir.to_string_lossy()).unwrap();
        let in_project = crate::db::create_session(&conn, Some(&p.id), None, None).unwrap();
        let loose = crate::db::create_session(&conn, None, None, None).unwrap();

        let Access::Ready(ws) = check(&conn, Some(&in_project.id)).unwrap() else {
            panic!("项目目录可用，应该带工具");
        };
        assert_eq!(
            ws.root().to_path_buf(),
            project_dir.canonicalize().unwrap(),
            "项目会话的工作目录必须是项目目录"
        );

        let Access::Ready(ws) = check(&conn, Some(&loose.id)).unwrap() else {
            panic!("未分组会话用设置里的目录");
        };
        assert_eq!(ws.root().to_path_buf(), global.canonicalize().unwrap());
    }

    /// 项目目录打不开时：`Broken` 要指向**项目**那一行的「修改目录」，不能把用户
    /// 支到设置面板去——那里改不了项目目录。
    #[test]
    fn a_broken_project_directory_points_at_the_project_menu() {
        let t = TempDb::new("project-broken");
        let conn = t.conn();
        let project_dir = t.dir_in("will-be-gone");
        settings::set_enabled(&conn, true).unwrap();
        let p = crate::deep::project::create(&conn, "项目", &project_dir.to_string_lossy()).unwrap();
        let s = crate::db::create_session(&conn, Some(&p.id), None, None).unwrap();
        std::fs::remove_dir(&project_dir).unwrap();

        let access = check(&conn, Some(&s.id)).unwrap();
        let Access::Broken { path, source } = &access else {
            panic!("目录没了该是 Broken：{access:?}");
        };
        assert!(path.contains("will-be-gone"), "{path}");
        assert_eq!(*source, WorkspaceSource::Project);
        let notice = access.notice().unwrap();
        assert!(notice.contains("修改目录"), "得指向项目那一行：{notice}");
        assert!(
            !notice.contains("设置 → 通用设置"),
            "项目目录坏了，设置里改不了：{notice}"
        );
    }

    /// 归档项目的会话**连门禁都过不去**：不发消息、不回落全局目录。
    #[test]
    fn an_archived_project_session_is_never_ready() {
        let t = TempDb::new("project-archived");
        let conn = t.conn();
        let global = t.dir_in("global");
        let project_dir = t.dir_in("archived");
        settings::set_workspace(&conn, Some(&global.to_string_lossy())).unwrap();
        settings::set_enabled(&conn, true).unwrap();
        let p = crate::deep::project::create(&conn, "项目", &project_dir.to_string_lossy()).unwrap();
        let s = crate::db::create_session(&conn, Some(&p.id), None, None).unwrap();
        crate::deep::project::archive(&conn, &p.id).unwrap();

        assert!(
            check(&conn, Some(&s.id)).is_err(),
            "归档会话是只读的，门禁不能放行，也不能拿全局目录顶上"
        );
    }

    /// 分组键按**有效目录**算：未分组会话都落在全局目录这一组；没有目录的也
    /// 只有一个桶，绝不按会话分开。
    #[test]
    fn the_group_key_is_the_effective_directory() {
        let t = TempDb::new("group-key");
        let conn = t.conn();
        let global = t.dir_in("global");
        settings::set_workspace(&conn, Some(&global.to_string_lossy())).unwrap();
        settings::set_enabled(&conn, true).unwrap();

        let a = crate::db::create_session(&conn, None, None, None).unwrap();
        let b = crate::db::create_session(&conn, None, None, None).unwrap();
        let key_a = group_key(&check(&conn, Some(&a.id)).unwrap());
        let key_b = group_key(&check(&conn, Some(&b.id)).unwrap());
        assert_eq!(key_a, key_b, "未分组会话必须同组");
        assert!(key_a.starts_with("dir:"), "{key_a}");

        settings::set_workspace(&conn, None).unwrap();
        let a = check(&conn, Some(&a.id)).unwrap();
        let b = check(&conn, Some(&b.id)).unwrap();
        assert_eq!(group_key(&a), NO_WORKSPACE_GROUP);
        assert_eq!(group_key(&b), NO_WORKSPACE_GROUP);
    }

    /// 没设过 → `NoWorkspace`。**这是一种正常状态，不是错误。**
    ///
    /// 不看深度AI 开关：工作目录属于基础功能，开关开不开都是这一档。
    #[test]
    fn without_a_workspace() {
        let t = TempDb::new("no-ws");
        let conn = t.conn();

        let access = check(&conn, None).unwrap();
        assert!(matches!(access, Access::NoWorkspace), "{access:?}");
        assert!(!access.tools_sent(), "没有工作目录就不许带本地工具出去");
        assert!(access.notice().unwrap().contains("指定工作目录"));
    }

    /// 设过、但目录没了 → `Broken`，而且**带着那个原始路径**。
    ///
    /// 不带路径的话，用户得到的是一句「你的工作目录有问题」——他还得自己去设置里
    /// 猜是哪一个、是不是被删了。
    #[test]
    fn a_workspace_that_vanished_says_which_one() {
        let t = TempDb::new("broken");
        let conn = t.conn();
        let real = t.dir_in("gone");
        settings::set_workspace(&conn, Some(&real.to_string_lossy())).unwrap();
        // 设完之后目录被删掉（盘符拔了、目录改名，都是一个形状）
        std::fs::remove_dir(&real).unwrap();

        let access = check(&conn, None).unwrap();
        let Access::Broken { path, .. } = &access else {
            panic!("目录没了该是 Broken：{access:?}");
        };
        assert!(path.contains("gone"), "得带出设置里那个路径：{path}");
        assert!(!access.tools_sent(), "打不开的工作目录等于没有本地工具");
        let notice = access.notice().unwrap();
        assert!(notice.contains("gone"), "提示里要点名是哪一个：{notice}");
        assert!(
            notice.contains("重新选一个"),
            "出路是重新选，不是「去设一个」——他已经设过了：{notice}"
        );
    }

    /// 三档不带工具的**都要说清「写了路径也看不了」**。
    ///
    /// 这条规矩是 2026-10-16 实测留下来的：`qwen2.5-7B-Instruct` 关着深度AI 时回的是
    /// 「请提供具体的工作目录路径，例如 C:\Users\…\Documents，这样我可以帮助你查看
    /// 该目录下的文件和文件夹」——它没编结果，但它承诺了一件不存在的事，于是用户
    /// 会乖乖把一个自己电脑上的目录名打进一条要发给服务商的消息里。
    ///
    /// 基础那条路（`memory::NO_TOOLS_NOTE`）里同样有这一条，由 `memory.rs` 自己的
    /// `the_no_tools_note_also_forbids_asking_for_a_path` 钉着。两处措辞各写各的，
    /// 但**这条规矩两边都不能少**——少了哪一边，那个模型就在哪一边漏。
    #[test]
    fn every_notice_says_the_path_would_not_help() {
        let t = TempDb::new("no-path-please");
        let conn = t.conn();

        let n = check(&conn, None).unwrap().notice().expect("没目录要交代一句");
        assert!(n.contains("没有工具"), "{n}");
        assert!(n.contains("设置"), "得说清去哪儿：{n}");
    }

    /// **有 MCP 工具时不许说「这一轮我手里没有工具」。**
    ///
    /// MCP 和工作目录是并列的：没有工作目录只说明**本机**那些工具用不了，而用户这句
    /// 要动电脑的话，AI 其实还能用 MCP 去办。说成「什么都没有」会让他以为这一轮
    /// 白问了。
    #[test]
    fn an_mcp_tool_without_a_workspace_does_not_claim_there_are_no_tools() {
        let t = TempDb::new("mcp-no-ws");
        let conn = t.conn();

        let n = check(&conn, None).unwrap()
            .notice_with_tools(2, 0)
            .expect("这一档仍然要交代一句");
        assert!(n.contains("MCP"), "得说清 MCP 还能用：{n}");
        assert!(
            !n.contains("我手里没有工具"),
            "有 MCP 工具的时候这句是假的：{n}"
        );
        assert!(
            n.contains("确认框"),
            "MCP 工具默认每次都问、可持久放行，得说：{n}"
        );

        let broken = Access::Broken {
            path: r"C:\没了".into(),
            source: WorkspaceSource::Setting,
        }
            .notice_with_tools(1, 0)
            .expect("打不开的那一档也要交代");
        assert!(broken.contains(r"C:\没了"), "仍然要点名是哪个目录：{broken}");
        assert!(broken.contains("MCP"), "{broken}");
    }

    /// **两句话都必须说清「哪些会问、哪些不问」。**
    ///
    /// 这条测试已经红过好几次，每次都是因为工具或放行规则往前走了：先是「写和改还没做」
    /// （写做出来了），再是「删和改还是不行」（覆盖也能做了）；E 那天加了启动应用；
    /// 第 ④ 步加了跑命令；2026-10-21 按风险放宽了确认（新建不问、覆盖/修改合并一次
    /// 本轮放行、终端按目录、界面按窗口、聚焦不问）——**它红着就是它在干活**。
    /// 那两句提示词是唯一一处会主动告诉用户「AI 能对它电脑做什么」的地方，
    /// 说慢了就是骗人。
    ///
    /// 判据始终是同一件事：用户在这一档里最想知道的是「它能自己动我的东西吗」，
    /// 答案必须逐字写在那儿——新建直接写，覆盖会问、会先备份，删除/改名/装程序只能走
    /// 终端而且**每一条终端命令都会弹确认框**，启动只认名字（不然用户会以为 AI 能启动
    /// 他想要的任何东西），而且启动、新建、只读命令已经放行、不用点确认。
    ///
    /// 现在有**三类**「不问就动手」，都得点名：启动应用、跑命令的只读白名单、新建文件。
    /// 光写「每次都要你点一下确认」反而成了假话——用户看着程序自己弹出来、看着
    /// `git status` 自己跑起来、或者看着文件直接写进去，会以为自己看花了眼。
    #[test]
    fn both_notices_say_what_asks_and_what_does_not() {
        let t = TempDb::new("write-said-out-loud");
        let conn = t.conn();
        settings::set_enabled(&conn, true).unwrap();

        let no_ws = check(&conn, None).unwrap().notice().unwrap();
        let broken = Access::Broken {
            path: r"C:\没了".into(),
            source: WorkspaceSource::Setting,
        }.notice().unwrap();

        for n in [&no_ws, &broken] {
            assert!(n.contains("写文件"), "得说清现在能写了：{n}");
            assert!(
                n.contains("新建直接写") && n.contains("不弹确认框"),
                "新建文件不问——不说的话用户会以为每个文件都要点：{n}"
            );
            assert!(
                n.contains("覆盖") && n.contains("备份"),
                "覆盖会问、会先备份，得说，不然用户不知道：{n}"
            );
            assert!(
                n.contains("本轮都允许所有文件改动"),
                "覆盖和修改共用一次本轮放行，得点名：{n}"
            );
            assert!(
                n.contains("删除") && n.contains("改名"),
                "删除和改名现在能做（走终端），得说清：{n}"
            );
            assert!(
                n.contains("终端") && n.contains("每一条终端命令都会弹确认框"),
                "终端是它们唯一的入口，而且默认每次都要问——这两句都得在：{n}"
            );
            assert!(
                n.contains("本轮都允许这个目录里的终端命令"),
                "终端点过一次之后本轮不再问，得说清——不然用户会以为还要一条条点：{n}"
            );
            assert!(
                n.contains("工作目录以外"),
                "终端不受工作目录限制，不能让人以为它还被圈着：{n}"
            );
            assert!(
                n.contains("开始菜单") && n.contains("只给名字"),
                "启动应用也能做了，而且只认名字——两句都是用户不知道的事实：{n}"
            );
            assert!(
                n.contains("这一类不用确认"),
                "启动应用已经放行，得说清——不然用户会以为每开一个窗口都要点：{n}"
            );
            // 跑命令：① 它得进「能做」那一列；② 白名单那几条要**点名说不用问**
            // （这一档唯一「不问就动」的地方，含糊过去就是骗人）；③ 其余照旧每次问。
            // 少了 ② 的话，用户看到 `git status` 自己跑起来会以为是自己看花了眼。
            assert!(n.contains("跑命令"), "跑命令也能做了，得说：{n}");
            assert!(
                n.contains("git 状态") && n.contains("不用问"),
                "白名单那几条要点名说清不用问——这是唯一一档会不问就动手的：{n}"
            );
            assert!(
                n.contains("`cargo check`") && n.contains("要确认"),
                "cargo check 会执行项目代码，不能让人以为它还免确认：{n}"
            );
            // 操作界面：只读的三件和聚焦不问，会动界面的第一次问、可本轮放行。
            // 两句都要在——只说「每次确认」会让用户以为聚焦/列窗口也要点，
            // 只说「不用确认」则更糟。
            assert!(
                n.contains("列窗口") && n.contains("等待") && n.contains("聚焦")
                    && n.contains("不用确认"),
                "只读的 UI 操作和聚焦不用确认，得说清：{n}"
            );
            assert!(
                n.contains("点击") && n.contains("设值") && n.contains("会弹确认框"),
                "会动界面的那一步默认要问，得说清：{n}"
            );
            assert!(
                n.contains("本轮都允许操作这个窗口"),
                "界面点过一次之后本轮对同一窗口不再问，得点名：{n}"
            );
            // 两句老话必须消失：它们都是假的，而假话比少一句危险
            assert!(!n.contains("写和改还没做"), "这句已经不是事实了：{n}");
            assert!(!n.contains("删和改还是不行"), "覆盖也算「改」，这句现在也不对了：{n}");
        }
    }
}
