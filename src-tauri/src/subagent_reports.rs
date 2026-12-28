//! 子 Agent 长结果的报告文件：落盘、卡片预览和清理。
//!
//! 只有正文超过 [`REPORT_THRESHOLD_CHARS`] 的长结果才写文件；短结果直接内联，
//! 不产生任何磁盘文件。文件放在项目的 `.kivai/subagent-results/<父会话 id>/`
//! 下，父会话删了/清空了这个目录跟着删；项目改目录时整棵目录搬到新根
//! （[`move_project_reports`]），项目硬删时整个删掉（[`remove_project_reports`]）。
//!
//! ## 为什么放在 crate 根，而不是 `deep::supervisor`
//!
//! 删会话/清空消息是**基础功能**的命令（[`crate::commands`]），而基础层约定
//! 不认识深度AI。报告清理是纯文件操作，放在这里让基础命令和 deep 都能用，
//! 不必为了删一个目录把 deep 依赖倒灌进基础层。
//!
//! ## 为什么是运行时写
//!
//! 子 Agent 的权限天花板可能是「仅可查看」或默认权限（写文件会撞确认），很多
//! 定义根本写不了；主模型写又要把一件事拆成建目录、写文件、回读三次工具调用。
//! 正文本来就是子 Agent 的最终回答，运行时在收尾时顺手打包成文件最省事，
//! 元数据（任务、模型、状态、时间）也最准。
//!
//! ## 文件是派生物
//!
//! 完整正文同时落在子会话里。写文件失败不影响派活，删文件也不丢历史；父对话
//! 拿到的卡片只是「要不要去读」的索引。

use crate::error::Result;
use rusqlite::{Connection, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 正文超过这个字数才落盘。短结果直接内联，省掉一次「读文件」的往返。
pub const REPORT_THRESHOLD_CHARS: usize = 2000;

/// 卡片里带多少字预览。
pub const PREVIEW_CHARS: usize = 300;

/// 单个报告文件的硬上限（字符）。防止模型一次运行写出几百 MB。
const REPORT_MAX_CHARS: usize = 512 * 1024;

/// 结果目录名（在 `.kivai/` 下）。
const RESULTS_DIR: &str = "subagent-results";

/// 一次报告写入的全部材料。
pub struct Report<'a> {
    /// 项目根目录（子 Agent 的工作目录）。
    pub root: &'a Path,
    /// 派活的那条用户会话；报告按它分目录。
    pub parent_session_id: &'a str,
    /// 这一次子 Agent 运行的会话 id。
    pub child_session_id: &'a str,
    pub agent_name: &'a str,
    pub model: &'a str,
    /// 交给子 Agent 的完整任务说明。
    pub task: &'a str,
    /// 子 Agent 交回的正文（完整，未截断）。
    pub text: &'a str,
    /// 完成 / 未跑完 / 已取消。
    pub status: &'a str,
    /// 已格式化的单行用量（输入/输出 token、工具次数、耗时）。
    /// 空串表示不写这一行。
    pub usage: &'a str,
    /// 失败原因；成功时为空。
    pub error: Option<&'a str>,
    pub started: SystemTime,
    pub finished: SystemTime,
}

/// 结果根目录：`<项目>/.kivai/subagent-results`。
pub fn results_root(root: &Path) -> PathBuf {
    root.join(".kivai").join(RESULTS_DIR)
}

/// 写一份报告。返回给模型看的相对路径（正斜杠）；不写或写失败返回 `None`。
///
/// 调用方不需要处理错误：报告是派生物，写失败时父对话会退回内联摘要。
pub fn write(report: &Report<'_>) -> Option<String> {
    if report.text.chars().count() <= REPORT_THRESHOLD_CHARS {
        return None;
    }
    if !safe_component(report.parent_session_id) {
        return None;
    }

    let root = results_root(report.root);
    if !ensure_root(&root) {
        return None;
    }
    let dir = root.join(report.parent_session_id);
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("[子 Agent] 建报告目录失败（{}）：{e}", dir.display());
        return None;
    }

    let name = file_name(report.agent_name, report.child_session_id, report.started);
    let path = dir.join(&name);
    let body = render(report);
    // 先写临时文件再改名：进程被强杀时不会留下半份报告，模型读到一半的正文
    // 比读不到更糟。
    let tmp = dir.join(format!(".{name}.tmp"));
    if let Err(e) = fs::write(&tmp, body) {
        eprintln!("[子 Agent] 写报告失败（{}）：{e}", tmp.display());
        return None;
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        eprintln!("[子 Agent] 保存报告失败（{}）：{e}", path.display());
        return None;
    }

    Some(format!(
        ".kivai/{RESULTS_DIR}/{}/{}",
        report.parent_session_id, name
    ))
}

/// 卡片开头那一段。截到 300 字，尽量停在段落边界；整份正文不足 300 字时原样返回。
pub fn preview(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let end = text
        .char_indices()
        .nth(max)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    let head = &text[..end];

    // 最后 40% 内有换行就停在那里；没有就硬截。太靠前的换行（比如开头就是一个
    // 标题行）不算边界，否则预览只剩标题。
    let floor = max * 3 / 5;
    if let Some(pos) = head.rfind('\n') {
        let cut = head[..pos].trim_end();
        if cut.chars().count() >= floor {
            return format!("{cut}…");
        }
    }
    format!("{}…", head.trim_end())
}

/// 校验一条界面要读的报告路径：必须是 `<root>/.kivai/subagent-results/<父会话>/`
/// 里的真文件，且这条父会话就是调用方给的会话。解析后的真实路径必须落在该会话
/// 的报告目录里（防符号链接和 `..`），越界或文件不在都返回 `None`。
pub fn checked_report_path(root: &Path, parent_session_id: &str, relative: &str) -> Option<PathBuf> {
    if !safe_component(parent_session_id) {
        return None;
    }
    let dir = fs::canonicalize(results_root(root).join(parent_session_id)).ok()?;
    let real = fs::canonicalize(root.join(relative)).ok()?;
    (real.is_file() && real.starts_with(&dir)).then_some(real)
}

/// 删掉一条父会话的报告目录。只动应用自己建的那一层，碰不到结果根里的别的东西。
pub fn remove_session_reports(root: &Path, parent_session_id: &str) {
    if !safe_component(parent_session_id) {
        return;
    }
    let dir = results_root(root).join(parent_session_id);
    if dir.is_dir()
        && let Err(e) = fs::remove_dir_all(&dir)
    {
        eprintln!("[子 Agent] 删除报告目录失败（{}）：{e}", dir.display());
    }
}

/// 删掉一个项目的全部报告（项目本身要被硬删时用）。
pub fn remove_project_reports(root: &Path) {
    let dir = results_root(root);
    if dir.is_dir()
        && let Err(e) = fs::remove_dir_all(&dir)
    {
        eprintln!("[子 Agent] 删除项目报告目录失败（{}）：{e}", dir.display());
    }
}

/// 项目目录变了：把整棵报告目录搬到新根上。
///
/// 报告是派生物，用户改项目路径时不该在旧目录留一份孤儿，所以这里**直接搬、
/// 不弹确认**。搬不动（权限、被占用、跨盘复制失败）只记日志、不拦改路径——
/// 路径改不成的代价比旧目录里多一份派生文件大得多。
///
/// 新根里已经有报告时按父会话目录合并：同名文件只可能是同一次运行的产物，
/// 留下目标那份；其余照搬。
pub fn move_project_reports(old_root: &Path, new_root: &Path) {
    let src = results_root(old_root);
    if !src.is_dir() || same_dir(old_root, new_root) {
        return;
    }
    let dst = results_root(new_root);
    if let Some(parent) = dst.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        eprintln!("[子 Agent] 建新报告目录失败（{}）：{e}", parent.display());
        return;
    }

    // 常见路径：目标还不存在，一次 rename 就完事（同盘时是原子的）。
    if !dst.exists() && fs::rename(&src, &dst).is_ok() {
        cleanup_old_root(&src);
        return;
    }

    // 跨盘、或者目标已存在：逐层合并，单个文件 rename 失败就复制再删。
    if let Err(e) = fs::create_dir_all(&dst) {
        eprintln!("[子 Agent] 建新报告目录失败（{}）：{e}", dst.display());
        return;
    }
    if let Err(e) = merge_move(&src, &dst) {
        eprintln!(
            "[子 Agent] 搬报告目录失败（{} → {}）：{e}",
            src.display(),
            dst.display()
        );
        return;
    }
    cleanup_old_root(&src);
}

/// 搬完把旧的那层空目录顺手收掉。`remove_dir` 只删空目录，`<旧根>/.kivai` 里
/// 若还有项目技能之类的东西，一次都不会碰。
fn cleanup_old_root(results: &Path) {
    let _ = fs::remove_dir(results);
    if let Some(kivai) = results.parent() {
        let _ = fs::remove_dir(kivai);
    }
}

/// 两个根指向同一个目录没有（大小写、斜杠不同也算同一个）。
fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// 把 `src` 里的东西逐项并进 `dst`。目录对目录递归合并，文件对文件视为同一份。
fn merge_move(src: &Path, dst: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if !to.exists() {
            if fs::rename(&from, &to).is_err() {
                copy_entry(&from, &to)?;
                remove_entry(&from)?;
            }
        } else if from.is_dir() && to.is_dir() {
            merge_move(&from, &to)?;
            let _ = fs::remove_dir(&from);
        } else if from.is_file() && to.is_file() {
            // 同名报告 = 同一次运行的产物，留一份就够。
            fs::remove_file(&from)?;
        } else {
            // 文件和目录撞名这种边角：换个不冲突的名字带过去，宁多勿丢。
            let alt = free_name(dst, &entry.file_name());
            if fs::rename(&from, &alt).is_err() {
                copy_entry(&from, &alt)?;
                remove_entry(&from)?;
            }
        }
    }
    Ok(())
}

fn free_name(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let direct = dir.join(name);
    if !direct.exists() {
        return direct;
    }
    let raw = Path::new(name);
    let stem = raw
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("moved");
    let ext = raw.extension().and_then(|s| s.to_str());
    for n in 2..1000 {
        let candidate = match ext {
            Some(ext) => dir.join(format!("{stem} ({n}).{ext}")),
            None => dir.join(format!("{stem} ({n})")),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-moved"))
}

fn copy_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_entry(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

fn remove_entry(src: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

/// 启动时扫一遍：父会话已经不存在的报告目录补删。
///
/// 正常删除路径会当场清掉；这里兜的是崩溃、外部删库、删除时文件被占用这几类
/// 留下的孤儿。只认「目录名 = 会话 id」，结果根里的 `.gitignore` 和别的文件不碰。
pub fn sweep_orphans(conn: &Connection) -> Result<()> {
    let projects: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT id, path FROM projects")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    for (project_id, path) in projects {
        let root = results_root(Path::new(&path));
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name == ".gitignore" || !entry.path().is_dir() {
                continue;
            }
            let live: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1 AND project_id = ?2)",
                params![name, project_id],
                |r| r.get(0),
            )?;
            if !live {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

/// 建结果根，顺手放一个只忽略本目录内容的 `.gitignore`。
///
/// 用户已有的 `.gitignore` 不覆盖：那是他的文件，不是我们的。
fn ensure_root(root: &Path) -> bool {
    if let Err(e) = fs::create_dir_all(root) {
        eprintln!("[子 Agent] 建报告根目录失败（{}）：{e}", root.display());
        return false;
    }
    let gitignore = root.join(".gitignore");
    if !gitignore.exists() {
        let _ = fs::write(
            &gitignore,
            "# Kivai 子 Agent 的中间报告，不提交\n*\n!.gitignore\n",
        );
    }
    true
}

fn render(report: &Report<'_>) -> String {
    let (body, clipped) = truncate_chars(report.text.trim(), REPORT_MAX_CHARS);
    let mut out = format!(
        "# 子 Agent 报告：{}\n\n\
         - 状态：{}\n\
         - 模型：{}\n\
         - 开始：{}\n\
         - 结束：{}\n\
         - 父会话：{}\n\
         - 子会话：{}\n",
        report.agent_name,
        report.status,
        report.model,
        fmt_time(report.started),
        fmt_time(report.finished),
        report.parent_session_id,
        report.child_session_id,
    );
    if !report.usage.is_empty() {
        out.push_str(&format!("- 用量：{}\n", report.usage));
    }
    if let Some(error) = report.error {
        let error = error.trim();
        if !error.is_empty() {
            out.push_str(&format!("- 错误：{error}\n"));
        }
    }
    out.push_str("\n## 任务\n\n");
    out.push_str(report.task.trim());
    out.push_str("\n\n## 结果\n\n");
    out.push_str(body);
    if clipped {
        out.push_str("\n\n（报告过长，已截断；完整正文在子会话里。）");
    }
    out.push('\n');
    out
}

fn file_name(agent_name: &str, child_session_id: &str, started: SystemTime) -> String {
    let ts = chrono::DateTime::<chrono::Local>::from(started).format("%Y%m%d-%H%M%S");
    let slug = safe_name(agent_name);
    let short: String = child_session_id.chars().take(8).collect();
    format!("{ts}-{slug}-{short}.md")
}

fn fmt_time(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(t)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// 文件名里不能出现的字符换掉。中文原样保留；Windows 的尾随点和空格也去掉。
fn safe_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            out.push('_');
        } else if ch.is_whitespace() {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    let out: String = out.chars().take(24).collect();
    let out = out
        .trim_end_matches(|c| matches!(c, '.' | ' ' | '-' | '_'))
        .to_string();
    if out.is_empty() {
        "subagent".to_string()
    } else {
        out
    }
}

/// 会话 id 只能是一段路径名。防的是外部把 `..` / 分隔符塞进来。
fn safe_component(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && id != "." && id != ".."
}

fn truncate_chars(text: &str, max: usize) -> (&str, bool) {
    match text.char_indices().nth(max) {
        Some((idx, _)) => (&text[..idx], true),
        None => (text, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("kivai-report-{tag}-{}", crate::db::new_id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn report<'a>(root: &'a Path, text: &'a str) -> Report<'a> {
        Report {
            root,
            parent_session_id: "parent-1",
            child_session_id: "child-1234567890",
            agent_name: "代码审查",
            model: "test-model",
            task: "看改动",
            text,
            status: "完成",
            usage: "输入 1.2K / 输出 300 token · 2 次工具调用 · 用时 5 秒",
            error: None,
            started: SystemTime::now() - Duration::from_secs(5),
            finished: SystemTime::now(),
        }
    }

    #[test]
    fn moving_reports_takes_the_whole_tree_to_the_new_root() {
        let old = temp_root("move-old");
        let new = temp_root("move-new");
        let body = "结论：没问题。\n\n".to_string() + &"证据".repeat(REPORT_THRESHOLD_CHARS);
        let rel = write(&report(&old, &body)).expect("长结果要落盘");
        assert!(old.join(".kivai/subagent-results").is_dir());

        move_project_reports(&old, &new);

        assert!(new.join(&rel).is_file(), "报告要出现在新根下");
        assert!(
            !old.join(".kivai/subagent-results").exists(),
            "旧根不该留下报告目录"
        );
        assert!(!old.join(".kivai").exists(), "旧根的 .kivai 空了，也该收掉");
        let _ = fs::remove_dir_all(&old);
        let _ = fs::remove_dir_all(&new);
    }

    #[test]
    fn moving_merges_into_an_existing_results_dir() {
        let old = temp_root("merge-old");
        let new = temp_root("merge-new");
        let body = "长".repeat(REPORT_THRESHOLD_CHARS + 1);
        write(&report(&old, &body)).expect("旧根的报告");
        let mut other = report(&new, &body);
        other.parent_session_id = "parent-2";
        let kept = write(&other).expect("新根已有的报告");

        move_project_reports(&old, &new);

        assert!(new.join(&kept).is_file(), "新根本来的报告不能被覆盖");
        let merged: Vec<_> = fs::read_dir(new.join(".kivai/subagent-results/parent-1"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(merged.len(), 1, "旧根的报告要并进来");
        let _ = fs::remove_dir_all(&old);
        let _ = fs::remove_dir_all(&new);
    }

    #[test]
    fn moving_to_the_same_dir_is_a_no_op() {
        let root = temp_root("same");
        let body = "长".repeat(REPORT_THRESHOLD_CHARS + 1);
        let rel = write(&report(&root, &body)).expect("报告要落盘");
        move_project_reports(&root, &root);
        assert!(root.join(&rel).is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn short_text_does_not_write_anything() {
        let root = temp_root("short");
        let text = "结".repeat(REPORT_THRESHOLD_CHARS);
        assert!(write(&report(&root, &text)).is_none());
        assert!(!results_root(&root).exists(), "短结果不该留下目录");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn long_text_writes_a_report_and_gitignore() {
        let root = temp_root("long");
        let text = format!("结论：没问题。\n\n{}", "证据".repeat(REPORT_THRESHOLD_CHARS));
        let path = write(&report(&root, &text)).expect("长结果要落盘");
        assert!(
            path.starts_with(".kivai/subagent-results/parent-1/"),
            "{path}"
        );

        let body = fs::read_to_string(root.join(&path)).unwrap();
        assert!(body.contains("子 Agent 报告：代码审查"));
        assert!(body.contains("- 状态：完成"));
        assert!(body.contains("- 模型：test-model"));
        assert!(body.contains("- 用量：输入 1.2K"), "{body}");
        assert!(body.contains("## 任务"));
        assert!(body.contains("看改动"));
        assert!(body.contains("## 结果"));
        assert!(body.contains("结论：没问题。"));
        assert!(results_root(&root).join(".gitignore").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn render_omits_usage_when_empty() {
        let root = temp_root("no-usage");
        let text = "长".repeat(REPORT_THRESHOLD_CHARS + 1);
        let mut report = report(&root, &text);
        report.usage = "";
        let path = write(&report).expect("长结果要落盘");
        let body = fs::read_to_string(root.join(&path)).unwrap();
        assert!(!body.contains("- 用量："), "{body}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_existing_gitignore_is_not_overwritten() {
        let root = temp_root("gitignore");
        let results = results_root(&root);
        fs::create_dir_all(&results).unwrap();
        fs::write(results.join(".gitignore"), "用户自己的规则\n").unwrap();

        let text = "长".repeat(REPORT_THRESHOLD_CHARS + 1);
        assert!(write(&report(&root, &text)).is_some());
        assert_eq!(
            fs::read_to_string(results.join(".gitignore")).unwrap(),
            "用户自己的规则\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preview_stops_at_a_paragraph_break() {
        let text = format!("{}\n{}", "甲".repeat(250), "乙".repeat(500));
        let p = preview(&text, PREVIEW_CHARS);
        assert!(p.ends_with('…'));
        assert!(p.chars().count() <= PREVIEW_CHARS + 1);
        assert!(p.starts_with('甲'));
    }

    #[test]
    fn preview_does_not_break_short_text() {
        assert_eq!(preview("结论", PREVIEW_CHARS), "结论");
    }

    #[test]
    fn file_names_are_safe_on_windows() {
        // 非法字符换成下划线；末尾的空占位会被去掉，免得文件名以 「_」 结尾。
        assert_eq!(safe_name(r#"a/b:c*?"<>|"#), "a_b_c");
        let name = file_name("代码 审查", "abcdefghi", SystemTime::now());
        assert!(name.ends_with("-代码-审查-abcdefgh.md"), "{name}");
    }

    #[test]
    fn cleanup_removes_only_the_session_folder() {
        let root = temp_root("cleanup");
        let results = results_root(&root);
        fs::create_dir_all(results.join("parent-1")).unwrap();
        fs::create_dir_all(results.join("parent-2")).unwrap();
        fs::write(results.join("keep.txt"), "x").unwrap();

        remove_session_reports(&root, "parent-1");
        assert!(!results.join("parent-1").exists());
        assert!(results.join("parent-2").exists());
        assert!(results.join("keep.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checked_report_path_only_accepts_files_inside_the_session_folder() {
        let root = temp_root("checked");
        let text = "长".repeat(REPORT_THRESHOLD_CHARS + 1);
        let rel = write(&report(&root, &text)).expect("长结果要落盘");
        let ok = checked_report_path(&root, "parent-1", &rel).expect("本会话的报告能读");
        assert!(ok.is_file());
        assert!(checked_report_path(&root, "parent-2", &rel).is_none(), "别的会话不能借道");
        assert!(checked_report_path(&root, "parent-1", "../parent-1/x.md").is_none());
        assert!(checked_report_path(&root, "../parent-1", &rel).is_none());
        assert!(checked_report_path(&root, "parent-1", ".kivai/subagent-results/parent-1/missing.md").is_none());

        // 目录里放个文件隔一层也不行
        let dir = results_root(&root).join("parent-1").join("sub");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.md"), "x").unwrap();
        assert!(checked_report_path(&root, "parent-1", ".kivai/subagent-results/parent-1/sub/a.md").is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_removes_folders_for_dead_sessions() {
        let root = temp_root("sweep");
        let db_path = root.join("kivai.db");
        let conn = crate::db::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
             VALUES ('p', '项目', ?1, NULL, 0, 0)",
            params![root.to_string_lossy()],
        )
        .unwrap();
        let live = crate::db::create_session(&conn, Some("p"), None, None).unwrap();

        let results = results_root(&root);
        fs::create_dir_all(results.join(&live.id)).unwrap();
        fs::create_dir_all(results.join("gone")).unwrap();
        fs::write(results.join(".gitignore"), "*\n").unwrap();

        sweep_orphans(&conn).unwrap();
        assert!(results.join(&live.id).exists());
        assert!(!results.join("gone").exists());
        assert!(results.join(".gitignore").exists());

        drop(conn);
        let _ = fs::remove_dir_all(&root);
    }
}
