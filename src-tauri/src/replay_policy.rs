//! 工具回放的分层判据。
//!
//! 这里回答的不是「用得多不多」，而是「这条结果丢了以后还能不能拿回来」：
//!
//! - [`ReplayClass::Clearable`]：外部快照（读文件、搜索、命令输出、网页，以及
//!   图片、UI 观察、记忆检索）。原文还在 `tool_turns` 里，冷启动时清成一句占位
//!   不会丢信息，需要时凭 `ar_…` 取回，或者重新调一次工具。
//! - [`ReplayClass::RecoverableOnly`]：改动、外部系统状态、用户决定。只能在硬
//!   超预算时换成「预览 + 句柄」，不能主动冷清理，更不能退化成裸「重新调用」。
//! - [`ReplayClass::NeverClear`]：取回归档本身。它没有 `ar_…` 句柄，清了就真
//!   拿不回来。
//!
//! 判据只有这一处。`turn::clear_cold_replay_results`、以后若加按回合预算，都
//! 走 [`can_clear_cold`] / [`classify`]，别在调用点再写一份工具名白名单。

use crate::domain::ToolOutcome;
use crate::tool_replay::ReplayCall;

/// 工具结果在回放里的处理档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayClass {
    /// 可以主动清成占位（句柄仍在）。
    Clearable,
    /// 可以换成预览/占位，但必须保留 `ar_…` 句柄，且不主动冷清理。
    RecoverableOnly,
    /// 永远不清。
    NeverClear,
}

/// 按工具名分档。
///
/// 未知工具一律按 [`ReplayClass::RecoverableOnly`]：它大概率是 MCP/自定义工具，
/// 结果可能是外部系统唯一的一份状态。宁可多留，也不要清掉一个我们不了解的东西。
pub fn classify(name: &str) -> ReplayClass {
    match name {
        // 外部快照：可重取，或原文可凭句柄取回。
        //
        // - 文件/目录/网页：重新读一次就是最新的；
        // - 图片（`kivai_read_image`）：读的是磁盘上的图，重取同上；
        // - 命令输出（`kivai_run_command`）：是命令日志的一份快照，不是在改外部状态；
        // - UI 观察（`kivai_ui_windows`、`kivai_ui_controls`）：它们是**当前这一瞬**
        //   的窗口/控件清单，本来就要求每次重新看，留着旧快照反而误导；
        // - 记忆检索（`kivai_memory_search`）：只读查询，原文在库里，重查即可。
        "kivai_read_file"
        | "kivai_fs_read"
        | "kivai_grep"
        | "kivai_glob"
        | "kivai_list_dir"
        | "kivai_search_files"
        | "kivai_read_page"
        | "kivai_read_image"
        | "kivai_run_command"
        | "kivai_shell"
        | "kivai_ui_windows"
        | "kivai_ui_controls"
        | "kivai_web_search"
        | "kivai_web_fetch"
        | "kivai_memory_search" => ReplayClass::Clearable,
        // 取回归档本身没有稳定句柄；清了就只剩「重新调用」。
        "kivai_tool_result" => ReplayClass::NeverClear,
        // 其余（写/改/删、MCP/自定义、子 Agent、动作类 UI、媒体生成、记忆/技能…）
        // 都按「只能换到句柄」处理。动作类 UI 特意留在这一档：
        // `kivai_ui_act` 在动界面、`kivai_ui_wait` 等的是一个**已经发生过**的结果；
        // `kivai_command_task` 既能取输出也能停进程，按更保守的那一面算——
        // 这些结果不是快照，重新做一次不等于同一件事。
        _ => ReplayClass::RecoverableOnly,
    }
}

/// 冷启动时能不能把这条结果清成占位。
///
/// 三个硬条件缺一不可：有稳定句柄、不是当时的拒绝、原文不是空的。前两个保证
/// 清掉之后还能取回；最后一个保证不会把一条本来就没有内容的调用再清一遍。
/// 工具名只决定它是否属于「可主动清」的那一档。
///
/// 老库（v1）的行没有 `archive_id`，第一个条件就把它们挡在外面：不区分工具名，
/// 一律不清——那时候清掉是真取不回来。
pub fn can_clear_cold(call: &ReplayCall) -> bool {
    if call.archive_id.trim().is_empty() {
        return false;
    }
    if call.outcome == Some(ToolOutcome::Denied) || call.result.trim().is_empty() {
        return false;
    }
    matches!(classify(&call.name), ReplayClass::Clearable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ToolSource;

    fn call(name: &str, archive_id: &str, result: &str) -> ReplayCall {
        ReplayCall {
            id: "c".into(),
            ui_id: "c".into(),
            name: name.into(),
            arguments: "{}".into(),
            result: result.into(),
            source: ToolSource::Deep,
            outcome: Some(ToolOutcome::Ok),
            summary: String::new(),
            result_chars: result.chars().count(),
            archive_id: archive_id.into(),
            wire: None,
        }
    }

    #[test]
    fn read_and_command_results_are_cold_clearable() {
        assert_eq!(classify("kivai_read_file"), ReplayClass::Clearable);
        assert_eq!(classify("kivai_run_command"), ReplayClass::Clearable);
        assert_eq!(classify("kivai_web_search"), ReplayClass::Clearable);
        assert!(can_clear_cold(&call("kivai_read_file", "ar_r_0_0", "内容")));
    }

    #[test]
    fn edits_and_unknown_tools_are_not_cold_clearable() {
        assert_eq!(classify("kivai_edit_file"), ReplayClass::RecoverableOnly);
        assert_eq!(classify("some_mcp_tool"), ReplayClass::RecoverableOnly);
        assert!(!can_clear_cold(&call(
            "kivai_edit_file",
            "ar_r_0_0",
            "已写入"
        )));
        assert!(!can_clear_cold(&call("some_mcp_tool", "ar_r_0_0", "ok")));
    }

    #[test]
    fn inspection_snapshots_are_cold_clearable() {
        // 图片、UI 观察、记忆检索都是快照：重取或重查即可，原文可凭
        // 句柄取回。
        for name in [
            "kivai_read_image",
            "kivai_ui_windows",
            "kivai_ui_controls",
            "kivai_memory_search",
        ] {
            assert_eq!(classify(name), ReplayClass::Clearable, "{name}");
            assert!(can_clear_cold(&call(name, "ar_r_0_0", "内容")), "{name}");
        }
    }

    #[test]
    fn ui_actions_and_command_tasks_are_not_cold_clearable() {
        // 这些是动作及其结果，不是快照：冷清理会让模型以为「没做过」。
        for name in ["kivai_ui_act", "kivai_ui_wait", "kivai_command_task"] {
            assert_eq!(classify(name), ReplayClass::RecoverableOnly, "{name}");
            assert!(!can_clear_cold(&call(name, "ar_r_0_0", "已执行")), "{name}");
        }
    }

    #[test]
    fn rows_without_a_handle_are_never_cleared_whatever_the_tool() {
        // v1 老行没有 `ar_…`：哪怕工具属于可清的那一档，也不能清。
        for name in ["kivai_read_file", "kivai_ui_windows", "kivai_memory_search"] {
            assert!(!can_clear_cold(&call(name, "", "内容")), "{name}");
        }
    }

    #[test]
    fn archive_retrieval_is_never_cleared() {
        assert_eq!(classify("kivai_tool_result"), ReplayClass::NeverClear);
        assert!(!can_clear_cold(&call("kivai_tool_result", "", "原文")));
    }

    #[test]
    fn missing_handle_denied_and_empty_are_never_cleared() {
        assert!(!can_clear_cold(&call("kivai_read_file", "", "内容")));
        let mut denied = call("kivai_read_file", "ar_r_0_0", "内容");
        denied.outcome = Some(ToolOutcome::Denied);
        assert!(!can_clear_cold(&denied));
        assert!(!can_clear_cold(&call("kivai_read_file", "ar_r_0_1", "   ")));
    }
}
