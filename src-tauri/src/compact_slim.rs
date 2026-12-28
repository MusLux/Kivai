//! L2：送给摘要模型的转录上的零成本规则瘦身。
//!
//! 既作用于压缩边界拼出来的转录（持久压缩和轮内压缩共用），也用于轮内
//! 请求级投影：超预算时把重复/失效的工具结果原地换成占位符，省下的量够回预算
//! 就不再花一次模型调用做摘要。**不碰**库里的消息、`tool_turns` 原文或读取去重。
//! 所有规则都只替换结果正文，调用行、成功/失败状态和顺序原样保留：
//!
//! - 完全重复的工具结果：留最新一条；
//! - 同一文件、被后一次读取**在转录里可见的行号**完全覆盖的旧读取；
//! - 先失败、后又用相同参数成功的旧失败；
//! - 读取失败、之后同一文件又成功读过的旧失败；
//! - 不同参数但输出完全相同的命令结果（重复日志）：留最新一条。
//!
//! 规则 2 特意只看转录里实际可见的行号：结果进转录前被裁到 [`TOOL_RESULT_TEXT`]
//! 字，后一次读 1–500 行时转录里可能只看得见前 25 行，按参数宣称「覆盖了 312–371
//! 行」就替换会把摘要模型唯一能看到的旧行段删掉。

use crate::domain::ToolOutcome;

/// 结果行在转录里保留的正文长度。和 `compact::TOOL_RESULT_CHARS` 一致；
/// 这里单独写一份是因为本轮规则要按「可见的那一段」判断行号覆盖。
pub(crate) const TOOL_RESULT_TEXT: usize = 1_200;

pub(crate) const DUPLICATE_PLACEHOLDER: &str =
    "〔正文省略：与最新一次完全相同的调用重复，以最新一次为准〕";
pub(crate) const SUPERSEDED_READ_PLACEHOLDER: &str =
    "〔正文省略：同一文件的行段已被最新一次读取覆盖，以最新一次为准〕";
pub(crate) const RETRIED_FAILURE_PLACEHOLDER: &str =
    "〔正文省略：这次调用当时失败，之后用相同参数重试成功，以之后那次为准〕";
pub(crate) const RESOLVED_READ_FAILURE_PLACEHOLDER: &str =
    "〔正文省略：这次读取当时失败，之后同一文件已成功读过，以之后那次为准〕";
pub(crate) const DUPLICATE_LOG_PLACEHOLDER: &str =
    "〔正文省略：与另一次命令执行的输出完全相同，以最新一次为准〕";

/// 一条工具结果行携带的元数据。构建转录时填好，规则只改 `body` 和对应行的
/// `text`，其它字段一律不动。
#[derive(Debug)]
pub(crate) struct SlimResult {
    pub(crate) name: String,
    /// 完整原始参数（未裁剪），用于规则 1/3 的精确匹配和规则 2 的路径解析。
    pub(crate) arguments: String,
    pub(crate) outcome: Option<ToolOutcome>,
    /// 完整结果正文；规则 1 用它判断「真的完全一样」。转录里另有裁剪后的可见正文。
    pub(crate) body: String,
    /// 结果行「｜」之前的部分，如 `【工具结果】成功｜`。
    pub(crate) prefix: String,
}

/// 转录里的一行。只有工具结果行带 `result`；调用行、用户/助手正文、旧会话
/// 的合并工具行都是纯文本，永不修改。
#[derive(Debug)]
pub(crate) struct SlimLine {
    pub(crate) text: String,
    pub(crate) result: Option<SlimResult>,
    /// 这一行是否被某条规则替换过。请求级投影靠它决定要不要改对应的
    /// `ChatMessage`；转录展开只看 `text`。
    pub(crate) replaced: bool,
}

impl SlimLine {
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            result: None,
            replaced: false,
        }
    }

    pub(crate) fn with_result(text: impl Into<String>, result: SlimResult) -> Self {
        Self {
            text: text.into(),
            result: Some(result),
            replaced: false,
        }
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct SlimStats {
    pub(crate) duplicates: usize,
    pub(crate) superseded_reads: usize,
    pub(crate) retried_failures: usize,
    pub(crate) resolved_read_failures: usize,
    pub(crate) duplicate_logs: usize,
    pub(crate) chars_before: usize,
    pub(crate) chars_after: usize,
}

impl SlimStats {
    pub(crate) fn replaced(&self) -> usize {
        self.duplicates
            + self.superseded_reads
            + self.retried_failures
            + self.resolved_read_failures
            + self.duplicate_logs
    }

    /// 有替换才打一行日志；没有就完全不写，别让每次压缩都多一行噪音。
    pub(crate) fn log(&self) {
        if self.replaced() == 0 {
            return;
        }
        eprintln!(
            "[kivai] L2 瘦身：重复 {}、覆盖读取 {}、重试失败 {}、读取失败已恢复 {}、重复日志 {}，{} 字 → {} 字",
            self.duplicates,
            self.superseded_reads,
            self.retried_failures,
            self.resolved_read_failures,
            self.duplicate_logs,
            self.chars_before,
            self.chars_after
        );
    }
}

/// 规则瘦身的入口。
///
/// `visible_result_chars` 是结果正文进转录时的裁剪长度；规则 2 只认这段可见
/// 文字里的行号，保证被替换的旧正文确实被后一次的**可见片段**整段越过。
pub(crate) fn slim(lines: &mut [SlimLine], visible_result_chars: usize) -> SlimStats {
    let mut stats = SlimStats {
        chars_before: line_chars(lines),
        ..SlimStats::default()
    };
    // 这些表只存行号，避免为了比较再克隆一份可能很大的结果正文。
    let mut duplicate_reps: Vec<usize> = Vec::new();
    let mut command_reps: Vec<usize> = Vec::new();
    let mut ok_calls: Vec<usize> = Vec::new();
    let mut later_reads: Vec<ReadSpan> = Vec::new();
    // 后一次成功读过的单个文件。规则 4 不要求后一次读到了具体行号：能成功
    // 打开并返回内容（包括「没改过」提示）就已经说明上一次失败被解决了。
    let mut ok_read_paths: Vec<String> = Vec::new();

    for i in (0..lines.len()).rev() {
        let Some(cur) = lines[i].result.as_ref() else {
            continue;
        };
        let outcome = cur.outcome;
        let name = cur.name.clone();
        let arguments = cur.arguments.clone();
        let read = read_args(cur);
        let body_chars = cur.body.chars().count();
        let mut replacement: Option<&'static str> = None;

        if outcome == Some(ToolOutcome::Ok) {
            if let Some((path, _)) = &read {
                ok_read_paths.push(path.clone());
            }
        }

        // 规则 2 最具体，先判；命中后这条不再参与规则 1/3。
        if let Some(span) = read_span(cur, visible_result_chars) {
            if later_reads
                .iter()
                .any(|newer| same_read_path(&newer.path, &span.path) && covers(newer, &span))
            {
                replacement = Some(SUPERSEDED_READ_PLACEHOLDER);
                stats.superseded_reads += 1;
            }
            // 无论自己有没有被替换，都作为更旧读取的「后一次」参与传递覆盖：
            // 区间包含关系是可传递的。
            later_reads.push(span);
        }

        if replacement.is_none() && outcome == Some(ToolOutcome::Failed) {
            let later_success = ok_calls.iter().any(|&j| {
                let other = lines[j].result.as_ref().expect("表里只有结果行");
                other.name == name && other.arguments == arguments
            });
            if later_success {
                replacement = Some(RETRIED_FAILURE_PLACEHOLDER);
                stats.retried_failures += 1;
            } else if let Some((path, _)) = &read {
                // 参数不完全一样也算：同文件后来读成功了，旧的失败正文只剩
                // 错误信息，没有后续价值。
                if ok_read_paths.iter().any(|p| same_read_path(p, path)) {
                    replacement = Some(RESOLVED_READ_FAILURE_PLACEHOLDER);
                    stats.resolved_read_failures += 1;
                }
            }
        }

        let mut is_new_representative = false;
        if replacement.is_none()
            && outcome == Some(ToolOutcome::Ok)
            && !cur.body.trim().is_empty()
        {
            let seen = duplicate_reps.iter().any(|&j| {
                let other = lines[j].result.as_ref().expect("表里只有结果行");
                other.name == name && other.arguments == arguments && other.body == cur.body
            });
            if seen {
                // 正文比占位符还短时替换只会更长，干脆不动。
                if body_chars > DUPLICATE_PLACEHOLDER.chars().count() {
                    replacement = Some(DUPLICATE_PLACEHOLDER);
                    stats.duplicates += 1;
                }
            } else {
                is_new_representative = true;
            }
        }

        // 规则 5：命令/终端输出不同参数但一字不差——典型是反复跑状态命令或
        // 日志被整段重打。调用行保留，模型仍知道跑过哪些命令。
        if replacement.is_none()
            && outcome == Some(ToolOutcome::Ok)
            && is_command_tool(&name)
            && !cur.body.trim().is_empty()
            && body_chars > DUPLICATE_LOG_PLACEHOLDER.chars().count()
        {
            let seen = command_reps.iter().any(|&j| {
                let other = lines[j].result.as_ref().expect("表里只有结果行");
                other.name == name && other.body == cur.body
            });
            if seen {
                replacement = Some(DUPLICATE_LOG_PLACEHOLDER);
                stats.duplicate_logs += 1;
            } else {
                command_reps.push(i);
            }
        }

        if let Some(placeholder) = replacement {
            let result = lines[i].result.as_mut().expect("刚刚还在");
            result.body = placeholder.to_string();
            lines[i].text = format!("{}{}", result.prefix, placeholder);
            lines[i].replaced = true;
        }

        if outcome == Some(ToolOutcome::Ok) {
            ok_calls.push(i);
        }
        if is_new_representative {
            duplicate_reps.push(i);
        }
    }

    stats.chars_after = line_chars(lines);
    stats
}

fn line_chars(lines: &[SlimLine]) -> usize {
    lines.iter().map(|line| line.text.chars().count()).sum()
}

/// 从工具结果的实时包装里读成败：`<result tool="…" status="ok|failed|denied">`。
///
/// 回放的历史结果没有这层包装，返回 `None`——不猜，规则 1/2/3 都会跳过它。
pub(crate) fn result_status(content: &str) -> Option<ToolOutcome> {
    let first = content.trim_start().lines().next()?;
    let tag_end = first.find('>')?;
    let tag = first[..tag_end].strip_prefix("<result")?;
    let idx = tag.find("status=\"")?;
    let rest = &tag[idx + "status=\"".len()..];
    let end = rest.find('"')?;
    match &rest[..end] {
        "ok" => Some(ToolOutcome::Ok),
        "failed" => Some(ToolOutcome::Failed),
        "denied" => Some(ToolOutcome::Denied),
        _ => None,
    }
}

/// 一次读文件在转录里可见的行段。
struct ReadSpan {
    path: String,
    start: usize,
    visible_end: usize,
    /// 结果正文本身超过了转录裁剪长度：可见片段没读到文件结尾。
    clipped: bool,
}

/// 单文件读取的路径与起始行。批量读（`paths`）没有单一可见行段，返回 `None`。
fn read_args(result: &SlimResult) -> Option<(String, usize)> {
    let args: serde_json::Value = serde_json::from_str(&result.arguments).ok()?;
    if args.get("paths").map(|v| !v.is_null()).unwrap_or(false) {
        return None;
    }
    // 按页读的 PDF 每次抽出的文字只是文档的一部分，行号也不是原文件的行号。
    // 让它参与「后一次读覆盖前一次」的瘦身，会错误地把整份文档的读取剪掉。
    if args
        .get("pages")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    let path = args.get("path")?.as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    let start = args
        .get("from_line")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    Some((normalize_path(path), start))
}

fn read_span(result: &SlimResult, visible_result_chars: usize) -> Option<ReadSpan> {
    if result.name != "kivai_read_file" || result.outcome != Some(ToolOutcome::Ok) {
        return None;
    }
    let (path, start) = read_args(result)?;

    let visible: String = result.body.chars().take(visible_result_chars).collect();
    let visible_end = last_numbered_line(&visible)?;
    let clipped = result.body.chars().count() > visible_result_chars;
    Some(ReadSpan {
        path,
        start,
        visible_end,
        clipped,
    })
}

fn is_command_tool(name: &str) -> bool {
    name == "kivai_run_command" || name == "kivai_shell"
}

/// 后一次读取是否覆盖前一次。后一次自己也被裁剪时，必须**严格越过**旧结果
/// 最后一行，才能保证旧行段整行都在后一次的可见片段里。
fn covers(newer: &ReadSpan, older: &ReadSpan) -> bool {
    newer.start <= older.start
        && newer.visible_end >= older.visible_end
        && (!newer.clipped || newer.visible_end > older.visible_end)
}

fn normalize_path(raw: &str) -> String {
    crate::tools::read_state::normalize(raw)
}

/// 路径相等，或一个绝对路径以「/另一个相对路径」结尾。不访问文件系统。
fn same_read_path(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (is_absolute(a), is_absolute(b)) {
        (true, false) => ends_at_component(a, b),
        (false, true) => ends_at_component(b, a),
        _ => false,
    }
}

fn is_absolute(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn ends_at_component(absolute: &str, relative: &str) -> bool {
    !relative.is_empty() && absolute.ends_with(&format!("/{relative}"))
}

/// 可见片段里最后一个行号行（`NN | …`）的行号。
fn last_numbered_line(text: &str) -> Option<usize> {
    text.lines().rev().find_map(numbered_line_no)
}

fn numbered_line_no(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    let digits: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    let rest = trimmed[digits.len()..].trim_start();
    rest.strip_prefix('|')?;
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_line(name: &str, arguments: &str, outcome: ToolOutcome, body: &str) -> SlimLine {
        let prefix = match outcome {
            ToolOutcome::Ok => "【工具结果】成功｜",
            ToolOutcome::Failed => "【工具结果】失败｜",
            ToolOutcome::Denied => "【工具结果】被拒绝｜",
        };
        let visible: String = body.chars().take(TOOL_RESULT_TEXT).collect();
        SlimLine::with_result(
            format!("{prefix}{visible}"),
            SlimResult {
                name: name.into(),
                arguments: arguments.into(),
                outcome: Some(outcome),
                body: body.into(),
                prefix: prefix.into(),
            },
        )
    }

    fn plain_result_line(name: &str, body: &str) -> SlimLine {
        let prefix = format!("【工具结果】{name}｜");
        let visible: String = body.chars().take(TOOL_RESULT_TEXT).collect();
        SlimLine::with_result(
            format!("{prefix}{visible}"),
            SlimResult {
                name: name.into(),
                arguments: String::new(),
                outcome: None,
                body: body.into(),
                prefix,
            },
        )
    }

    fn read_args(path: &str, from: usize, max: Option<usize>) -> String {
        match max {
            Some(n) => format!(r#"{{"path":"{path}","from_line":{from},"max_lines":{n}}}"#),
            None => format!(r#"{{"path":"{path}","from_line":{from}}}"#),
        }
    }

    fn file_body(from: usize, to: usize) -> String {
        (from..=to)
            .map(|n| format!("{n} | line {n}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 每行够长，让 90 行左右就超过 1200 字的转录裁剪。
    fn padded_file_body(from: usize, to: usize) -> String {
        (from..=to)
            .map(|n| format!("{n} | line {n} 这是一段较长的文件内容 padding"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn texts(lines: &[SlimLine]) -> Vec<String> {
        lines.iter().map(|line| line.text.clone()).collect()
    }

    #[test]
    fn duplicate_call_keeps_the_newest_result() {
        let args = r#"{"path":"src/a.rs"}"#;
        // 正文要比占位符长，否则「省略」反而更长，规则会正确地不替换。
        let body = "同样的内容".repeat(20);
        let mut lines = vec![
            result_line("kivai_read_file", args, ToolOutcome::Ok, &body),
            plain_result_line("note", "中间隔一条"),
            result_line("kivai_read_file", args, ToolOutcome::Ok, &body),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicates, 1);
        assert_eq!(lines[0].result.as_ref().unwrap().body, DUPLICATE_PLACEHOLDER);
        assert_eq!(lines[2].result.as_ref().unwrap().body, body);
        assert!(lines[2].text.contains(&body));
        assert_eq!(lines[0].text, format!("【工具结果】成功｜{DUPLICATE_PLACEHOLDER}"));
    }

    #[test]
    fn duplicate_requires_identical_full_result() {
        let args = r#"{"path":"src/a.rs"}"#;
        let shared: String = "共".repeat(TOOL_RESULT_TEXT);
        let mut lines = vec![
            result_line("kivai_read_file", args, ToolOutcome::Ok, &format!("{shared}旧")),
            result_line("kivai_read_file", args, ToolOutcome::Ok, &format!("{shared}新")),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicates, 0, "可见部分一样、完整正文不同，不能算重复");
    }

    #[test]
    fn duplicate_skips_empty_and_denied_results() {
        let args = r#"{"path":"src/a.rs"}"#;
        let mut lines = vec![
            result_line("kivai_read_file", args, ToolOutcome::Ok, ""),
            result_line("kivai_read_file", args, ToolOutcome::Ok, ""),
            result_line("kivai_read_file", args, ToolOutcome::Denied, "拒绝理由"),
            result_line("kivai_read_file", args, ToolOutcome::Denied, "拒绝理由"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicates, 0);
        assert!(texts(&lines)[2].contains("拒绝理由"));
        assert!(texts(&lines)[3].contains("拒绝理由"));
    }

    #[test]
    fn duplicate_does_not_use_a_read_replaced_representative() {
        // 最新一次读取覆盖了前两次；被覆盖的那两条正文都替换成「覆盖」占位，
        // 不能因为它们两个一样就再把其中一条标成「重复」。
        let old = result_line(
            "kivai_read_file",
            &read_args("src/a.rs", 1, Some(5)),
            ToolOutcome::Ok,
            &file_body(1, 5),
        );
        let same = result_line(
            "kivai_read_file",
            &read_args("src/a.rs", 1, Some(5)),
            ToolOutcome::Ok,
            &file_body(1, 5),
        );
        let newer = result_line(
            "kivai_read_file",
            &read_args("src/a.rs", 1, Some(20)),
            ToolOutcome::Ok,
            &file_body(1, 20),
        );
        let mut lines = vec![old, same, newer];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 2);
        assert_eq!(stats.duplicates, 0);
        assert!(lines[2].text.contains("line 20"));
    }

    #[test]
    fn read_same_path_visible_range_covered_is_superseded() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(40)),
                ToolOutcome::Ok,
                &file_body(1, 40),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 1);
        assert_eq!(
            lines[0].result.as_ref().unwrap().body,
            SUPERSEDED_READ_PLACEHOLDER
        );
        assert!(lines[1].text.contains("line 40"));
    }

    #[test]
    fn read_range_not_covered_is_untouched() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(40)),
                ToolOutcome::Ok,
                &file_body(1, 40),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 20, Some(10)),
                ToolOutcome::Ok,
                &file_body(20, 29),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 0);
        assert!(lines[0].text.contains("line 40"));
    }

    #[test]
    fn read_newer_start_must_not_be_after_older_start() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 5, Some(10)),
                ToolOutcome::Ok,
                &file_body(5, 14),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 0, "后一次从更后面开始，没覆盖第 1–4 行");
    }

    #[test]
    fn read_clipped_newer_must_pass_the_old_last_line() {
        // 后一次正文被 1200 字裁掉，可见片段只到第 80 行左右；旧结果最后一行
        // 是第 90 行——虽然参数上覆盖了，转录里其实看不见，不能替换。
        let old = result_line(
            "kivai_read_file",
            &read_args("src/a.rs", 1, Some(90)),
            ToolOutcome::Ok,
            &padded_file_body(1, 90),
        );
        let newer = result_line(
            "kivai_read_file",
            &read_args("src/a.rs", 1, Some(200)),
            ToolOutcome::Ok,
            &padded_file_body(1, 200),
        );
        let mut lines = vec![old, newer];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 0);
        assert!(lines[0].text.contains("line 30"), "旧正文可见部分还在");
    }

    #[test]
    fn read_fully_visible_newer_can_cover_same_last_line() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 1, "后一次没被裁剪，同一行段也算覆盖");
    }

    #[test]
    fn read_covering_lines_outside_the_visible_clip_are_not_used() {
        // 参数上后一次读到 200 行，但两次的可见片段都被裁在同一位置——
        // 转录里看不见旧结果的结尾，不能只凭参数声称的覆盖范围替换。
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(90)),
                ToolOutcome::Ok,
                &padded_file_body(1, 90),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(200)),
                ToolOutcome::Ok,
                &padded_file_body(1, 200),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 0);
    }

    #[test]
    fn read_unchanged_stub_is_not_a_coverer() {
        let stub = "这个文件自上次读取后没有改过，这里不重复了。";
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                stub,
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 0);
        assert!(lines[0].text.contains("line 10"));
    }

    #[test]
    fn read_batch_paths_are_never_slimmed() {
        let batch = r#"{"paths":["a.rs","b.rs"],"from_line":1,"max_lines":5}"#;
        let mut lines = vec![
            result_line("kivai_read_file", batch, ToolOutcome::Ok, "a.rs\nb.rs"),
            result_line("kivai_read_file", batch, ToolOutcome::Ok, "a.rs\nb.rs"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.replaced(), 0);
    }

    /// 按页读的 PDF：行号是抽出来那几页的行号，不能拿去比「后一次覆盖前一次」。
    #[test]
    fn paged_pdf_read_has_no_slimmable_span() {
        let paged = SlimResult {
            name: "kivai_read_file".into(),
            arguments: r#"{"path":"a.pdf","pages":"1-2"}"#.into(),
            outcome: Some(ToolOutcome::Ok),
            body: file_body(1, 10),
            prefix: String::new(),
        };
        assert!(super::read_args(&paged).is_none());

        let whole = SlimResult {
            name: "kivai_read_file".into(),
            arguments: r#"{"path":"a.pdf"}"#.into(),
            outcome: Some(ToolOutcome::Ok),
            body: file_body(1, 10),
            prefix: String::new(),
        };
        assert_eq!(super::read_args(&whole), Some(("a.pdf".to_string(), 1)));
    }

    #[test]
    fn read_relative_and_absolute_paths_match_by_suffix() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args(r"E:\\work\\src\\a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(40)),
                ToolOutcome::Ok,
                &file_body(1, 40),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 1);
    }

    #[test]
    fn read_relative_suffix_respects_component_boundary() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                &read_args(r"E:\\work\\xsrc\\a.rs", 1, Some(10)),
                ToolOutcome::Ok,
                &file_body(1, 10),
            ),
            result_line(
                "kivai_read_file",
                &read_args("src/a.rs", 1, Some(40)),
                ToolOutcome::Ok,
                &file_body(1, 40),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.superseded_reads, 0, "xsrc 不是 src 的前缀边界");
    }

    #[test]
    fn failed_call_superseded_only_by_a_later_success() {
        let args = r#"{"cmd":"cargo check"}"#;
        let mut lines = vec![
            result_line("kivai_run_command", args, ToolOutcome::Failed, "编译错误 A"),
            result_line("kivai_run_command", args, ToolOutcome::Ok, "全部通过"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.retried_failures, 1);
        assert_eq!(
            lines[0].result.as_ref().unwrap().body,
            RETRIED_FAILURE_PLACEHOLDER
        );
        assert!(lines[0].text.starts_with("【工具结果】失败｜"));
    }

    #[test]
    fn failed_call_without_later_success_is_untouched() {
        let args = r#"{"cmd":"cargo check"}"#;
        let mut lines = vec![
            result_line("kivai_run_command", args, ToolOutcome::Failed, "编译错误 A"),
            result_line("kivai_run_command", args, ToolOutcome::Failed, "编译错误 B"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.retried_failures, 0);
        assert!(lines[0].text.contains("编译错误 A"));
    }

    #[test]
    fn failure_after_success_is_untouched() {
        let args = r#"{"cmd":"cargo check"}"#;
        let mut lines = vec![
            result_line("kivai_run_command", args, ToolOutcome::Ok, "全部通过"),
            result_line("kivai_run_command", args, ToolOutcome::Failed, "后来失败了"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.retried_failures, 0);
        assert!(lines[1].text.contains("后来失败了"));
    }

    #[test]
    fn denied_call_is_never_rewritten() {
        let args = r#"{"cmd":"rm -rf /"}"#;
        let mut lines = vec![
            result_line("kivai_run_command", args, ToolOutcome::Denied, "在工作目录之外"),
            result_line("kivai_run_command", args, ToolOutcome::Ok, "后来允许了"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.replaced(), 0);
        assert!(lines[0].text.contains("在工作目录之外"));
    }

    #[test]
    fn failed_read_is_superseded_by_a_later_successful_read() {
        let body = file_body(1, 30).repeat(2);
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                r#"{"path":"src/a.rs","from_line":1}"#,
                ToolOutcome::Failed,
                "读取失败：文件不存在",
            ),
            result_line(
                "kivai_read_file",
                r#"{"path":"src/a.rs","from_line":10}"#,
                ToolOutcome::Ok,
                &body,
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.resolved_read_failures, 1);
        assert_eq!(
            lines[0].result.as_ref().unwrap().body,
            RESOLVED_READ_FAILURE_PLACEHOLDER
        );
        assert!(lines[0].text.starts_with("【工具结果】失败｜"));
    }

    #[test]
    fn failed_read_without_a_later_success_is_untouched() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                r#"{"path":"src/a.rs"}"#,
                ToolOutcome::Failed,
                "读取失败：文件不存在",
            ),
            result_line(
                "kivai_read_file",
                r#"{"path":"src/b.rs"}"#,
                ToolOutcome::Ok,
                &file_body(1, 30).repeat(2),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.resolved_read_failures, 0);
        assert!(lines[0].text.contains("文件不存在"));
    }

    #[test]
    fn failed_batch_read_is_never_superseded_by_a_single_path_read() {
        let mut lines = vec![
            result_line(
                "kivai_read_file",
                r#"{"paths":["src/a.rs","src/b.rs"]}"#,
                ToolOutcome::Failed,
                "批量读取里有失败",
            ),
            result_line(
                "kivai_read_file",
                r#"{"path":"src/a.rs"}"#,
                ToolOutcome::Ok,
                &file_body(1, 30).repeat(2),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.resolved_read_failures, 0);
        assert!(lines[0].text.contains("批量读取里有失败"));
    }

    #[test]
    fn duplicate_command_output_with_different_arguments_keeps_the_newest() {
        let body = "long command output ".repeat(30);
        let mut lines = vec![
            result_line(
                "kivai_run_command",
                r#"{"cmd":"git status"}"#,
                ToolOutcome::Ok,
                &body,
            ),
            result_line(
                "kivai_run_command",
                r#"{"cmd":"git status --short"}"#,
                ToolOutcome::Ok,
                &body,
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicate_logs, 1);
        assert_eq!(
            lines[0].result.as_ref().unwrap().body,
            DUPLICATE_LOG_PLACEHOLDER
        );
        assert_eq!(lines[1].result.as_ref().unwrap().body, body);
    }

    #[test]
    fn duplicate_command_output_requires_a_non_trivial_body() {
        let mut lines = vec![
            result_line(
                "kivai_run_command",
                r#"{"cmd":"true"}"#,
                ToolOutcome::Ok,
                "ok",
            ),
            result_line(
                "kivai_run_command",
                r#"{"cmd":"echo ok"}"#,
                ToolOutcome::Ok,
                "ok",
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicate_logs, 0);
    }

    #[test]
    fn different_command_output_is_untouched() {
        let mut lines = vec![
            result_line(
                "kivai_run_command",
                r#"{"cmd":"git status"}"#,
                ToolOutcome::Ok,
                &"第一个输出 ".repeat(30),
            ),
            result_line(
                "kivai_run_command",
                r#"{"cmd":"git log"}"#,
                ToolOutcome::Ok,
                &"第二个输出 ".repeat(30),
            ),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicate_logs, 0);
    }

    #[test]
    fn identical_command_calls_still_use_the_exact_duplicate_rule() {
        let args = r#"{"cmd":"git status"}"#;
        let body = "same output ".repeat(30);
        let mut lines = vec![
            result_line("kivai_run_command", args, ToolOutcome::Ok, &body),
            result_line("kivai_run_command", args, ToolOutcome::Ok, &body),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.duplicates, 1);
        assert_eq!(stats.duplicate_logs, 0);
    }

    #[test]
    fn call_lines_and_plain_lines_are_never_modified() {
        let mut lines = vec![
            SlimLine::plain("用户：请修 bug"),
            SlimLine::plain("【工具调用】kivai_read_file {}"),
            SlimLine::plain("助手：好的"),
        ];
        let before = texts(&lines);
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.replaced(), 0);
        assert_eq!(texts(&lines), before);
    }

    #[test]
    fn combined_tools_line_is_never_parsed() {
        let mut lines = vec![SlimLine::plain(
            "【工具调用】kivai_read_file {}｜成功｜a.rs",
        )];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.replaced(), 0);
        assert_eq!(lines[0].text, "【工具调用】kivai_read_file {}｜成功｜a.rs");
    }

    #[test]
    fn result_status_reads_the_live_wrapper() {
        assert_eq!(
            result_status("<result tool=\"x\" status=\"ok\">\n正文\n</result>"),
            Some(ToolOutcome::Ok)
        );
        assert_eq!(
            result_status("<result tool=\"x\" status=\"failed\">\n错误\n</result>"),
            Some(ToolOutcome::Failed)
        );
        assert_eq!(
            result_status("<result tool=\"x\" status=\"denied\">\n理由\n</result>"),
            Some(ToolOutcome::Denied)
        );
        assert_eq!(result_status("没有包装的历史结果"), None);
    }

    #[test]
    fn in_run_unwrapped_results_are_not_slimmed() {
        let mut lines = vec![
            plain_result_line("kivai_read_file", "同样的内容"),
            plain_result_line("kivai_read_file", "同样的内容"),
        ];
        let stats = slim(&mut lines, TOOL_RESULT_TEXT);
        assert_eq!(stats.replaced(), 0, "不知道成败的历史结果一律不动");
    }

    #[test]
    fn placeholders_preserve_the_result_prefix() {
        let args = r#"{"path":"src/a.rs"}"#;
        let body = "同样的内容".repeat(20);
        let mut lines = vec![
            result_line("kivai_read_file", args, ToolOutcome::Ok, &body),
            result_line("kivai_read_file", args, ToolOutcome::Ok, &body),
        ];
        slim(&mut lines, TOOL_RESULT_TEXT);
        assert!(lines[0].text.starts_with("【工具结果】成功｜"));
        assert!(lines[0].text.contains(DUPLICATE_PLACEHOLDER));
    }

    #[test]
    fn slimming_keeps_turn_prefixes_for_ptl_drop() {
        let args = r#"{"path":"src/a.rs"}"#;
        let mut lines = vec![
            SlimLine::plain("用户：看看这个文件"),
            result_line("kivai_read_file", args, ToolOutcome::Ok, "同样的内容"),
            SlimLine::plain("助手：好的"),
            result_line("kivai_read_file", args, ToolOutcome::Ok, "同样的内容"),
            SlimLine::plain("用户：继续"),
        ];
        slim(&mut lines, TOOL_RESULT_TEXT);
        let starts: Vec<&str> = lines
            .iter()
            .map(|line| line.text.as_str())
            .filter(|text| text.starts_with("用户：") || text.starts_with("助手："))
            .collect();
        assert_eq!(starts, vec!["用户：看看这个文件", "助手：好的", "用户：继续"]);
        assert!(lines.iter().all(|line| !line.text.starts_with("〔")));
    }
}
