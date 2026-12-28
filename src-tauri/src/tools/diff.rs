//! 工具改完文件之后，给**人**看的一份 unified diff。
//!
//! ## 它不发给模型
//!
//! 模型已经拿到工具自己的文字结果（改了哪个文件、几行、备份在哪），并且在改之前
//! 看过 `kivai_read_file` 的内容。再把整份 diff 回灌进请求，等于同一件事说两遍，
//! 还要为它付上下文。这一份只走 `StreamEvent::ToolResult` 和 `ToolTrace`，落进界面。
//!
//! ## 为什么不引 diff 库
//!
//! 只需要「两份文本 → 带上下文的 hunk」，不需要三方合并、也不追求最短编辑脚本。
//! 引一个 crate 会让出包多一份依赖，而这里的做法是：先剥掉公共前缀/后缀（一次改几行
//! 的文件，中间那截本来就很短），中间那截再用 LCS 贪心回溯；中间大到不合理时直接
//! 退化成「整段删、整段加」——那也是一份合法的 diff，只是不漂亮。
//!
//! ## 上限
//!
//! 一次工具调用最多攒 [`MAX_BYTES`]。超了就不再往里写，只留一句「后面的没显示」。
//! diff 是给人扫一眼的，不是给数据库存的全文；工具结果和备份才是全文的出处。

use std::sync::Mutex;

/// 一次工具调用最多攒多少字节的 diff。
pub const MAX_BYTES: usize = 48 * 1024;
/// hunk 前后各带几行上下文（和 `git diff` 默认一样）。
const CONTEXT: usize = 3;
/// 中间段 LCS 矩阵最多多少格。4M 格 = 16 MB 的 `u32`，一次调用用完就丢。
const MAX_CELLS: usize = 4_000_000;

/// 一次工具调用里所有文件的 diff，攒在一起交给轨迹。
///
/// 工具通过 [`ToolCtx::diffs`](crate::tools::ToolCtx) 拿到它；拿不到时（测试、
/// 直接调工具的实现）也就没有 diff——不影响落盘，只是界面没有那一块。
pub struct DiffBuffer {
    state: Mutex<State>,
}

struct State {
    text: String,
    /// 已经超过上限：后面的 diff 不再写，免得一份大补丁把消息撑爆。
    full: bool,
}

impl Default for DiffBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl DiffBuffer {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                text: String::new(),
                full: false,
            }),
        }
    }

    /// 记一个文件的改动。`old` 为 `None` 表示新建，`new` 为 `None` 表示删除。
    ///
    /// 路径标签由调用方给（通常是相对工作目录的 `/` 分隔路径）。内容没变时
    /// 什么也不记。
    pub fn record(&self, path: &str, old: Option<&str>, new: Option<&str>) {
        let body = unified(path, old, new);
        if body.is_empty() {
            return;
        }
        let mut state = match self.state.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.full {
            return;
        }
        if state.text.len() + body.len() > MAX_BYTES {
            // 第一段就超限时也要留一截：只写一句「后面的没显示」会让界面
            // 一片空白，用户以为文件根本没变。
            let room = MAX_BYTES.saturating_sub(state.text.len());
            let cut = floor_boundary(&body, room.saturating_sub(96));
            if cut > 0 {
                state.text.push_str(&body[..cut]);
                state.text.push_str(
                    "\n……（这次调用的改动太多，只显示了开头的部分，后面的 diff 没有显示。）\n",
                );
            } else {
                state.text.push_str(
                    "\n……（这次调用的改动太多，后面的 diff 没有显示。）\n",
                );
            }
            state.full = true;
            return;
        }
        state.text.push_str(&body);
    }

    /// 取走攒下的全部 diff。没有内容时返回 `None`——空字符串不该写进轨迹。
    pub fn take(&self) -> Option<String> {
        let mut state = match self.state.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.text.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut state.text))
        }
    }
}

/// 两份文本的 unified diff。没有差别时返回空串（连同文件头也不给）。
///
/// 换行一律按 `\n` 比；比较和输出都去掉行尾的 `\r`，否则 CRLF 文件里的每一行
/// 都会显示成一个带不可见字符的行。
pub fn unified(path: &str, old: Option<&str>, new: Option<&str>) -> String {
    let old_text = old.unwrap_or("");
    let new_text = new.unwrap_or("");
    let old_label = if old.is_some() {
        format!("a/{path}")
    } else {
        "/dev/null".to_string()
    };
    let new_label = if new.is_some() {
        format!("b/{path}")
    } else {
        "/dev/null".to_string()
    };

    if old_text == new_text {
        // 内容一模一样，但「文件在不在」变了：新建/删除的是空文件。
        if old.is_some() != new.is_some() {
            return format!(
                "--- {old_label}\n+++ {new_label}\n@@ -0,0 +0,0 @@\n\
                 （空文件{}；没有内容可以逐行显示）\n",
                if new.is_some() { "被创建" } else { "被删除" }
            );
        }
        return String::new();
    }

    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    let ops = diff_ops(&old_lines, &new_lines);

    if !ops.iter().any(|op| !matches!(op, Op::Same(_))) {
        // 逐行内容相同，但字节不同：只改了 CRLF/LF，或者文件末尾换行。
        // 这不是「没变」，必须让人看见，否则界面会显示什么改动都没有。
        return format!(
            "--- {old_label}\n+++ {new_label}\n@@ -1 +1 @@\n\
             （内容逐行相同，只有换行符（CRLF/LF）或文件末尾的换行变了）\n"
        );
    }

    let mut out = String::new();
    out.push_str(&format!("--- {old_label}\n+++ {new_label}\n"));
    write_hunks(&mut out, &ops);
    out
}

/// 按字节截断到一个 UTF-8 边界。
fn floor_boundary(text: &str, mut at: usize) -> usize {
    if at >= text.len() {
        return text.len();
    }
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    // `"a\n"` 按 `\n` 切会多出一个空尾巴；它不是文件里的一行。
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
        .into_iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

enum Op<'a> {
    Same(&'a str),
    Del(&'a str),
    Ins(&'a str),
}

fn diff_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<Op<'a>> {
    let n = a.len();
    let m = b.len();

    // 公共前缀/后缀先剥掉：一次「改三行」的调用，中间那截通常只有几行，
    // LCS 的矩阵也就小得可以接受。
    let mut prefix = 0;
    while prefix < n && prefix < m && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < n - prefix && suffix < m - prefix
        && a[n - 1 - suffix] == b[m - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(n.max(m));
    for line in &a[..prefix] {
        ops.push(Op::Same(line));
    }
    ops.extend(diff_mid(
        &a[prefix..n - suffix],
        &b[prefix..m - suffix],
    ));
    for line in &a[n - suffix..] {
        ops.push(Op::Same(line));
    }
    ops
}

/// 中间那一段的逐行比较。大到不合理时退化成整段替换。
fn diff_mid<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<Op<'a>> {
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return b.iter().map(|line| Op::Ins(line)).collect();
    }
    if m == 0 {
        return a.iter().map(|line| Op::Del(line)).collect();
    }

    // 一行一个元素，所以 n*m 就是矩阵格数。超过上限就别硬算：一份「整段删、
    // 整段加」的 diff 仍然能让人看出「这里被整体换掉了」。
    if (n + 1).saturating_mul(m + 1) > MAX_CELLS {
        let mut ops = Vec::with_capacity(n + m);
        ops.extend(a.iter().map(|line| Op::Del(line)));
        ops.extend(b.iter().map(|line| Op::Ins(line)));
        return ops;
    }

    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * w + j] = if a[i] == b[j] {
                dp[(i + 1) * w + j + 1] + 1
            } else {
                dp[(i + 1) * w + j].max(dp[i * w + j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let mut i = 0;
    let mut j = 0;
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(Op::Same(a[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
            ops.push(Op::Del(a[i]));
            i += 1;
        } else {
            ops.push(Op::Ins(b[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Del(a[i]));
        i += 1;
    }
    while j < m {
        ops.push(Op::Ins(b[j]));
        j += 1;
    }
    ops
}

/// 把操作序列写成 hunk：每处改动前后各带 [`CONTEXT`] 行，挨得近的合并成一个。
fn write_hunks(out: &mut String, ops: &[Op<'_>]) {
    // 每个位置之前，新旧文件各走到第几行（1 起）。
    let mut old_at = vec![0usize; ops.len() + 1];
    let mut new_at = vec![0usize; ops.len() + 1];
    let mut old_line = 1;
    let mut new_line = 1;
    for (i, op) in ops.iter().enumerate() {
        old_at[i] = old_line;
        new_at[i] = new_line;
        match op {
            Op::Same(_) => {
                old_line += 1;
                new_line += 1;
            }
            Op::Del(_) => old_line += 1,
            Op::Ins(_) => new_line += 1,
        }
    }
    old_at[ops.len()] = old_line;
    new_at[ops.len()] = new_line;

    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, Op::Same(_)))
        .map(|(i, _)| i)
        .collect();
    if changes.is_empty() {
        return;
    }

    // 分组：两处改动之间隔了不超过 2*CONTEXT 行就并成一个 hunk。
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut first = changes[0];
    let mut last = changes[0];
    for &c in &changes[1..] {
        if c - last <= 2 * CONTEXT {
            last = c;
        } else {
            groups.push((first, last));
            first = c;
            last = c;
        }
    }
    groups.push((first, last));

    for (first, last) in groups {
        let start = first.saturating_sub(CONTEXT);
        let end = (last + CONTEXT + 1).min(ops.len());

        let old_count = ops[start..end]
            .iter()
            .filter(|op| !matches!(op, Op::Ins(_)))
            .count();
        let new_count = ops[start..end]
            .iter()
            .filter(|op| !matches!(op, Op::Del(_)))
            .count();
        // 空范围按 unified diff 的规矩指到「前一行」。
        let old_start = if old_count == 0 {
            old_at[start].saturating_sub(1)
        } else {
            old_at[start]
        };
        let new_start = if new_count == 0 {
            new_at[start].saturating_sub(1)
        } else {
            new_at[start]
        };

        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(old_start, old_count),
            range(new_start, new_count)
        ));
        for op in &ops[start..end] {
            let (mark, line) = match op {
                Op::Same(line) => (' ', *line),
                Op::Del(line) => ('-', *line),
                Op::Ins(line) => ('+', *line),
            };
            out.push(mark);
            out.push_str(line);
            out.push('\n');
        }
    }
}

fn range(start: usize, count: usize) -> String {
    if count == 1 {
        start.to_string()
    } else {
        format!("{start},{count}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一处改动带上下文，行号对得上。
    #[test]
    fn a_single_change_gets_a_hunk_with_context() {
        let diff = unified(
            "src/a.rs",
            Some("a\nb\nc\nd\ne\nf\ng\n"),
            Some("a\nb\nX\nd\ne\nf\ng\n"),
        );
        assert!(diff.starts_with("--- a/src/a.rs\n+++ b/src/a.rs\n"));
        // 改动后面只带 3 行上下文（d/e/f），`g` 是第 4 行，不进这个 hunk。
        assert!(diff.contains("@@ -1,6 +1,6 @@"), "{diff}");
        assert!(diff.contains("-c\n"), "{diff}");
        assert!(diff.contains("+X\n"), "{diff}");
    }

    /// 新建文件：旧标签是 `/dev/null`，全是加号。
    #[test]
    fn a_new_file_is_all_additions() {
        let diff = unified("new.txt", None, Some("line one\nline two\n"));
        assert!(diff.starts_with("--- /dev/null\n+++ b/new.txt\n"));
        assert!(diff.contains("@@ -0,0 +1,2 @@"), "{diff}");
        assert!(diff.contains("+line one\n+line two\n"), "{diff}");
    }

    /// 删除文件：新标签是 `/dev/null`，全是减号。
    #[test]
    fn a_deleted_file_is_all_deletions() {
        let diff = unified("old.txt", Some("gone\n"), None);
        assert!(diff.contains("--- a/old.txt\n+++ /dev/null\n"));
        assert!(diff.contains("@@ -1 +0,0 @@"), "{diff}");
        assert!(diff.contains("-gone\n"), "{diff}");
    }

    #[test]
    fn unchanged_text_produces_nothing() {
        assert!(unified("a.txt", Some("same\n"), Some("same\n")).is_empty());
    }

    /// CRLF 和 LF 的同一份内容不算改动；CRLF 的 `\r` 也不该出现在输出里。
    #[test]
    fn crlf_is_compared_as_text() {
        let diff = unified("a.txt", Some("a\r\nb\r\n"), Some("a\r\nb\r\n"));
        assert!(diff.is_empty());
        let changed = unified("a.txt", Some("a\r\nb\r\n"), Some("a\r\nc\r\n"));
        assert!(!changed.contains('\r'), "{changed:?}");
        assert!(changed.contains("-b\n+c\n"), "{changed:?}");
    }

    /// 隔得远的两处改动拆成两个 hunk；挨得近的并成一个。
    #[test]
    fn distant_changes_are_separate_hunks() {
        let old = (1..=30).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        let mut new_lines: Vec<String> = (1..=30).map(|i| i.to_string()).collect();
        new_lines[1] = "two".into();
        new_lines[27] = "twenty-eight".into();
        let new = new_lines.join("\n");
        let diff = unified("n.txt", Some(&old), Some(&new));
        assert_eq!(diff.matches("@@ ").count(), 2, "{diff}");
    }

    /// 只改行尾（CRLF ↔ LF）或末尾换行不算「没变」。
    #[test]
    fn line_ending_only_changes_are_still_shown() {
        let crlf = unified("a.txt", Some("a\nb\n"), Some("a\r\nb\r\n"));
        assert!(crlf.contains("只有换行符"), "{crlf}");
        let trailing = unified("a.txt", Some("a\n"), Some("a"));
        assert!(trailing.contains("只有换行符"), "{trailing}");
        // 完全一样时仍然什么都不给。
        assert!(unified("a.txt", Some("a\n"), Some("a\n")).is_empty());
    }

    #[test]
    fn an_empty_file_created_or_deleted_is_visible() {
        let created = unified("empty.txt", None, Some(""));
        assert!(created.contains("被创建"), "{created}");
        let deleted = unified("empty.txt", Some(""), None);
        assert!(deleted.contains("被删除"), "{deleted}");
    }

    /// 第一段就超限时，至少给出开头一截，而不是整段消失。
    #[test]
    fn a_body_larger_than_the_whole_budget_still_shows_its_start() {
        let buf = DiffBuffer::new();
        let new = format!("{}\n", "x".repeat(MAX_BYTES + 4096));
        buf.record("huge.txt", None, Some(&new));
        let text = buf.take().expect("至少要有开头一截");
        assert!(text.contains("huge.txt"), "{}", &text[..text.len().min(200)]);
        assert!(text.contains("只显示了开头的部分"), "{text}");
        assert!(text.len() >= 1024, "不能只剩一句说明：{}", text.len());
    }

    /// 缓冲区的上限是硬的：超了之后只留一句说明，不再往下写。
    #[test]
    fn the_buffer_stops_at_its_limit() {
        let buf = DiffBuffer::new();
        let old = (0..4000).map(|i| format!("old {i}")).collect::<Vec<_>>().join("\n");
        let new = (0..4000).map(|i| format!("new {i}")).collect::<Vec<_>>().join("\n");
        for _ in 0..10 {
            buf.record("big.txt", Some(&old), Some(&new));
        }
        let text = buf.take().expect("至少有第一份");
        assert!(text.len() <= MAX_BYTES + 200, "攒下来的比上限多太多：{}", text.len());
        assert!(text.contains("后面的 diff 没有显示"), "超限必须明说");
    }
}
