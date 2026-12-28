//! 运行环境摘要：本地日期、操作系统、终端、工作目录是否 git 仓库。
//!
//! 注入上下文，不做成查询工具：日期和环境在一轮里不会变，放 system 头里零成本；
//! 日期跨天时由 `context_snapshot::prepare_section` 追加一条更新消息，头部基线
//! 保持逐字不变，前缀缓存不受影响。
//!
//! 环境变量**不在这里**：不把整份 env 注入提示词（含密钥、体积大），模型需要时
//! 自己用终端命令查。

use std::path::Path;

/// 本地日期（`YYYY-MM-DD`）。只到日：时分秒每轮都在变，进头部会破坏前缀缓存；
/// 模型真要精确时间可以跑终端命令查。
pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn os_label() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

fn shell_label() -> Option<&'static str> {
    crate::deep::tools::shell_backend::ShellBackend::current()
        .ok()
        .map(|b| b.label())
}

/// 拼出「运行环境」那一节正文（不含前导空行）。
///
/// - `with_tools`：这一轮有本机终端工具时写「终端」和「工作目录是否 git 仓库」
///   两行。基础路径（没有本机工具）传 `false`，免得为了用不上的信息去探测终端，
///   也不告诉一个看不了磁盘的模型「工作目录是什么仓库」。
/// - `root`：会话的有效目录；`with_tools` 为真且有目录时才有 git 一行。
pub fn section(root: Option<&Path>, with_tools: bool) -> String {
    let mut out = String::from("## 运行环境\n\n");
    out.push_str(&format!("- 今天：{}（本地日期）\n", today()));
    out.push_str(&format!("- 系统：{}\n", os_label()));
    if with_tools {
        match shell_label() {
            Some(label) => out.push_str(&format!("- 终端：{label}\n")),
            None => out.push_str("- 终端：未找到可用的终端\n"),
        }
        if let Some(root) = root {
            let is_git = root.join(".git").exists();
            out.push_str(&format!(
                "- 工作目录是 git 仓库：{}\n",
                if is_git { "是" } else { "否" }
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kivai-env-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn today_looks_like_a_date() {
        let t = today();
        assert_eq!(t.len(), 10, "{t}");
        assert_eq!(t.chars().filter(|c| *c == '-').count(), 2, "{t}");
        assert!(t.chars().all(|c| c.is_ascii_digit() || c == '-'), "{t}");
    }

    #[test]
    fn section_reports_git_repo_and_skips_tool_lines_without_tools() {
        let dir = temp_dir("git");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let with_tools = section(Some(&dir), true);
        assert!(with_tools.starts_with("## 运行环境\n"), "{with_tools}");
        assert!(with_tools.contains(&format!("今天：{}", today())));
        assert!(with_tools.contains("系统："));
        assert!(with_tools.contains("终端："));
        assert!(with_tools.contains("工作目录是 git 仓库：是"));

        let plain = section(Some(&dir), false);
        assert!(plain.contains(&format!("今天：{}", today())));
        assert!(!plain.contains("终端："), "{plain}");
        assert!(!plain.contains("git 仓库"), "{plain}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn section_reports_non_git_directory_as_no() {
        let dir = temp_dir("nogit");
        let text = section(Some(&dir), true);
        assert!(text.contains("工作目录是 git 仓库：否"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
