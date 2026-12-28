//! **基础那条路**（没有本机工具的一轮）回复末尾该添的那句说明。
//!
//! ## 什么时候会走到「没有工具」
//!
//! 2026-10-28 之后，工作目录和本机工具都是**基础功能**，不再看深度AI 的开关。
//! 基础这条路之所以仍然存在，只剩两种原因：
//!
//! - 没指定工作目录，或者指定的那个现在打不开（[`crate::deep::gate::Access`]
//!   的 `NoWorkspace` / `Broken`）——基础功能没配好；
//! - 会话挂在项目下、而深度AI 关着（`Access::Off`）——**项目仍归深度AI**，
//!   项目目录不能在开关关着时放出来。
//!
//! 两种情况都是「这一轮请求里压根没带 `tools`」，所以读文件/写文件/跑命令在这里
//! 不是被拒绝，是**不存在**。缺的只是一句指路的话。
//!
//! ## 添在回复里
//!
//! 用户 2026-10-16 定的：添在回复**末尾**，不挂在别处。挂横幅时同一个屏幕上会有两处
//! 各说各的——横幅写着「它看不到你的文件」，正文里却摆着一份编出来的文件清单；而且
//! 横幅活不过一次重开，用户恰恰是重开之后才会照着这句话去设置里找。
//!
//! ## 编出来的工具痕迹
//!
//! 模型看见历史里有过工具结果，就会照着编一份。那只是**文字**，不是权限，但用户会当真。
//! 所以 [`note`] 认出这种正文时优先点破，指路反而排在后面：那时候用户最该知道的
//! 是「上面那段是假的」。
//!
//! ## 工作目录状态由门禁回答
//!
//! 指路的话不再自己猜，直接问 [`gate::check`]：判断「哪种原因导致没工具」只准有一处。
//! 门禁答不上来（比如归档会话）时不添——宁可不说话，也不能说错。

use crate::deep::gate::{self, Access};
use crate::provider;
use rusqlite::Connection;

/// **项目会话 + 深度AI 关着**时那句指路的话。
///
/// 和 [`gate`] 里那两句、[`crate::memory`] 的 no-tools 说明是同一件事的不同说法；
/// 改能力清单时一起改。
const PROJECT_OFF_HINT: &str = "（**这个会话挂在项目下，项目仍属于深度AI**：这一轮我手里\
     没有任何工具，看不到你的文件、也打不开程序。去「设置 → 深度设置」把深度AI 打开——\
     项目目录只有在打开之后才可用。打开之后我能看目录、读文件、搜文件、写文件\
     （新建直接写、**不弹确认框**；覆盖会先弹一下，覆盖之前会自动备份旧内容）、\
     启动「开始菜单」里有的程序，以及在这个项目目录里跑命令——跑命令默认每一条都要\
     你点一下确认，只有看 git 状态/改动/历史这几条只读的不用问（`cargo check` 会执行\
     项目里的构建脚本，要确认）。\
     如果你问的其实不是文件本身，忽略这段就行。）";

/// 该添在回复末尾的那段话（**不含**前面的分隔）。末尾的换行和 `---`
/// 由 [`provider::as_reply_note`] 统一加。
fn hint_for(access: &Access) -> Option<String> {
    match access {
        // 项目会话仍归深度AI：指到深度设置，不能指到通用设置。
        Access::Off => Some(PROJECT_OFF_HINT.to_string()),
        // 没配好工作目录：门禁那两句已经写清了「缺什么、去哪儿补」。
        Access::NoWorkspace | Access::Broken { .. } => access.notice_with_tools(0, 0),
        // 有工作目录就不该走基础这条路。真走到了也别撒谎说「我没有工具」。
        Access::Ready(_) => None,
    }
}

/// 这一轮回复**末尾**该添的那段说明（没有就是 `None`）。
///
/// 两种来源：
///
/// - 这一轮里编出了一份工具结果：点破它 + 指路。**优先**于指路那句话。
/// - 这一句像是在要求动他的电脑（前端 `needsComputer` 判的），而这一轮确实没有
///   本机工具：告诉他缺什么、去哪儿补。
///
/// `session_id` 用来问门禁：项目会话和未分组会话缺工具的原因不一样，指的地方也不一样
/// （深度设置 vs 通用设置）。
pub fn note(
    conn: &Connection,
    session_id: &str,
    needs_computer: bool,
    faked_tool: Option<&str>,
) -> Option<String> {
    // 编出来的那段**不看门禁**：这一轮压根没带工具出去，那是事实，和为什么没带无关。
    // 要防的是「用户把那段假清单当真」，这种事一秒钟都不能拖。
    if let Some(tool) = faked_tool {
        return Some(provider::as_reply_note(
            &provider::text_tool_result_hint_without_tools(tool),
        ));
    }

    if !needs_computer {
        return None;
    }

    // 门禁是「为什么没有工具」的唯一判据。答不上来就不添（例如归档会话）。
    let access = gate::check(conn, Some(session_id)).ok()?;
    hint_for(&access).map(|hint| provider::as_reply_note(&hint))
}

/// **基础**那条路认出「把工具调用写成了正文」之后该添的那段话。
///
/// 和 [`note`] 的 `faked_tool` 分支是同一种处境：这一轮没有本机工具，写出来的调用
/// 只可能是模型照着历史演的。不用 `Connection`，也不用问门禁——「调用没有发生」
/// 这句话和为什么没有工具无关。
pub fn call_note(tool: &str) -> String {
    provider::as_reply_note(&provider::text_tool_call_hint_without_tools(tool))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::settings;
    use std::path::PathBuf;

    /// 一个真的 SQLite 文件。内存库不行——`db::open` 是照文件开的。
    struct TempDb {
        dir: PathBuf,
        db: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-offreply-{tag}-{}",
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

    fn loose_session(conn: &Connection) -> String {
        crate::db::create_session(conn, None, None, None).unwrap().id
    }

    /// 有工作目录时**不指路**：这一轮本来就有工具，基础这条路不该被走到；
    /// 真走到了也不能替模型说「我没有工具」。
    #[test]
    fn a_ready_workspace_gets_no_pointer() {
        let t = TempDb::new("ready");
        let conn = t.conn();
        let real = t.dir_in("proj");
        settings::set_workspace(&conn, Some(&real.to_string_lossy())).unwrap();
        let sid = loose_session(&conn);

        assert!(note(&conn, &sid, true, None).is_none());
        assert!(note(&conn, &sid, false, None).is_none());
    }

    /// 没设工作目录：要动电脑才指路，而且指到**通用设置**（工作目录的新家）。
    #[test]
    fn a_computer_request_without_a_workspace_gets_a_pointer() {
        let t = TempDb::new("nows");
        let conn = t.conn();
        let sid = loose_session(&conn);

        assert!(
            note(&conn, &sid, false, None).is_none(),
            "「今天天气怎么样」这种不该被添上任何东西"
        );

        let n = note(&conn, &sid, true, None).expect("没目录 + 要动电脑 = 该指路");
        assert!(n.starts_with("\n\n---"), "要和模型自己的话分开：{n}");
        assert!(n.contains("通用设置"), "工作目录已经不在深度设置里了：{n}");
        assert!(n.contains("工作目录"), "得说清缺的是什么：{n}");
        assert!(n.contains("写文件") && n.contains("跑命令"), "能做什么得说准：{n}");
        assert!(!n.contains("深度AI 关着"), "工作目录不再受那个开关管：{n}");
    }

    /// 设过但目录没了：指回**通用设置**重新选，不能指到深度设置。
    #[test]
    fn a_broken_workspace_points_back_at_general_settings() {
        let t = TempDb::new("broken");
        let conn = t.conn();
        let gone = t.dir_in("gone");
        settings::set_workspace(&conn, Some(&gone.to_string_lossy())).unwrap();
        std::fs::remove_dir(&gone).unwrap();
        let sid = loose_session(&conn);

        let n = note(&conn, &sid, true, None).expect("目录坏了 + 要动电脑 = 该指路");
        assert!(n.contains("通用设置") && n.contains("重新选"), "{n}");
        assert!(n.contains("gone"), "得点名是哪个目录：{n}");
    }

    /// **项目会话 + 深度AI 关着**：项目仍归深度AI，所以指到**深度设置**。
    /// 哪怕设置里有一个完全可用的全局目录也一样——项目会话只认项目目录。
    #[test]
    fn a_project_session_points_at_deep_settings() {
        let t = TempDb::new("project-off");
        let conn = t.conn();
        let global = t.dir_in("global");
        let project_dir = t.dir_in("project");
        settings::set_workspace(&conn, Some(&global.to_string_lossy())).unwrap();
        let p = crate::deep::project::create(&conn, "项目", &project_dir.to_string_lossy()).unwrap();
        let sid = crate::db::create_session(&conn, Some(&p.id), None, None).unwrap().id;

        assert!(!settings::enabled_raw(&conn));
        let n = note(&conn, &sid, true, None).expect("项目 + 开关关着 = 该指路");
        assert!(n.contains("深度设置") && n.contains("深度AI"), "{n}");
        assert!(!n.contains("通用设置"), "项目目录在通用设置里改不了：{n}");
    }

    /// 编出来的**调用**不看门禁：这一轮没有工具，写出来的调用一定是假的。
    /// 提示里要念出那个名字，并说清「没有执行」。
    #[test]
    fn a_fake_call_is_flagged_without_looking_at_the_gate() {
        let note = call_note("where_is");
        assert!(note.contains("没有执行"), "得说清调用没发生：{note}");
        assert!(note.contains("where_is"), "得念出它想调的那个名字：{note}");
        assert!(note.contains("通用设置"), "结尾仍然要指路：{note}");
    }

    /// 编出来的工具结果**优先**点破：两个条件都命中时，用户最该知道的是
    /// 「上面那份清单是假的」，而不是「去哪儿补工作目录」。
    #[test]
    fn a_faked_tool_result_is_called_out_and_wins_over_the_pointer() {
        let t = TempDb::new("fake");
        let conn = t.conn();
        let sid = loose_session(&conn);

        let n = note(&conn, &sid, true, Some("kivai_list_dir")).unwrap();
        assert!(n.contains("编"), "得点破它：{n}");
        assert!(n.contains("kivai_list_dir"), "得指名道姓：{n}");
        assert!(
            !n.contains("这一轮我手里没有任何工具"),
            "这时候要说的是「那段是假的」，不是指路：{n}"
        );
        assert!(n.contains("通用设置"), "但去处还是得给：{n}");
    }
}
