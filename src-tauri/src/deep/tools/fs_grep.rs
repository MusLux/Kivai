//! `kivai_grep` —— 在文件**内容**里搜。
//!
//! ## 和 `kivai_search_files` 的分工
//!
//! 那个按**文件名**找（「那个配置文件在哪」），这个按**内容**找
//! （「谁引用了这个函数」）。两者都只读，但代价差一个数量级：按名字只需要
//! 目录项，按内容要打开并读每一个文件。所以这里的闸更多，而且**每一道闸
//! 到了上限都要说出来**——模型知道「结果没给全」才会收窄范围，不知道的话
//! 它会拿一份残缺的清单下结论。
//!
//! ## 编码
//!
//! 文本的编码识别统一在 [`crate::text_encoding`]（UTF-8 → chardetng →
//! GBK/Big5/Shift_JIS/EUC-JP/EUC-KR 候选集）。这里只负责「解不干净就跳过」：
//! 猜错比跳过更糟——模型会拿着乱码当真内容。
//!
//! ## 上限
//!
//! - 匹配数：默认 250，最多 [`limits::GREP_RESULTS_MAX`]；
//! - 读过的文件：最多 [`limits::GREP_FILES`]；
//! - 读过的总字节：最多 [`limits::GREP_SCAN_BYTES`]；
//! - 目录项：和按名字搜共用 [`limits::SEARCH_VISIT`]；
//! - 输出：最多 [`limits::GREP_OUTPUT_BYTES`]，超了明说。
//!
//! 单文件超过 [`limits::GREP_FILE_BYTES`] 直接跳过（日志、压缩包、数据库），
//! 前 8 KB 里有 NUL 的按二进制跳过。

use super::fs_search::SKIP_DIRS;
use super::{
    Risk, Tool, ToolCtx, ToolLimits, arg_str, arg_str_opt, arg_usize_opt, human_size, limits,
};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// 一行最多摆多少字符。再长就不是「一行代码」，多半是压缩过的 JSON 或日志。
const LINE_CHARS: usize = 300;

pub struct Grep;

#[async_trait::async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "kivai_grep"
    }

    fn description(&self) -> &'static str {
        "在文件**内容**里搜（按名字搜用 kivai_search_files）。默认正则；\
         fixed_strings 按字面量，case_insensitive 忽略大小写。path 可为目录或文件；\
         默认限工作目录、MCP 工具源码目录和 mcp.json，完全权限任意位置。\
         跳过 .git / node_modules / target / dist / build、二进制、UTF-16 和超过 \
         2 MB 的文件；文本自动识别 UTF-8/GBK/Big5/Shift_JIS，解不干净的跳过。\
         输出 `路径:行号: 内容`（上下文行用 `-`）。默认最多 250 处、5000 文件 / 64 MB，\
         到顶明说「结果没给全」。缩小范围：pattern 写具体、用 glob，或 path 指到子目录。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "要找的内容。默认 Rust 正则（如 `fn\\s+main`、`TODO|FIXME`）；fixed_strings 按字面量。"
                },
                "path": {
                    "type": "string",
                    "description": "起始目录/文件，默认工作目录。"
                },
                "glob": {
                    "type": "string",
                    "description": "只搜匹配的通名，逗号分隔（如 `*.rs,*.ts`；不支持花括号）。带 `/` 按相对路径匹配。"
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "忽略大小写。默认 false。"
                },
                "fixed_strings": {
                    "type": "boolean",
                    "description": "pattern 按普通文本而非正则。默认 false。"
                },
                "context": {
                    "type": "integer",
                    "description": "每处匹配前后各带几行上下文，0–5，默认 0。"
                },
                "max_results": {
                    "type": "integer",
                    "description": "最多返回多少处，默认 250，最多 500。"
                }
            },
            "required": ["pattern"]
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            max_items: Some(limits::GREP_RESULTS_MAX),
            max_output_bytes: Some(limits::GREP_OUTPUT_BYTES),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let pattern = arg_str(args, "pattern")?;
        let raw = arg_str_opt(args, "path").unwrap_or_else(|| ".".to_string());

        let case_insensitive = args
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fixed_strings = args
            .get("fixed_strings")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let context = arg_usize_opt(args, "context").unwrap_or(0).min(limits::GREP_CONTEXT_MAX);
        let max_results = arg_usize_opt(args, "max_results")
            .unwrap_or(limits::GREP_RESULTS)
            .clamp(1, limits::GREP_RESULTS_MAX);

        let source = if fixed_strings {
            regex::escape(&pattern)
        } else {
            pattern.clone()
        };
        let re = RegexBuilder::new(&source)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| {
                ToolFailure::failed(format!(
                    "正则表达式写错了：{e}。改一下 pattern，或者用 fixed_strings=true 按字面量搜。"
                ))
            })?;

        let globs = match arg_str_opt(args, "glob") {
            Some(spec) => Some(parse_globs(&spec)?),
            None => None,
        };

        let root = super::fs_common::resolve_for_read(ctx, &raw)?;
        let location = display(&root);
        let cancel = ctx.cancel.clone();
        let report = tokio::task::spawn_blocking(move || {
            walk(&root, &re, globs.as_deref(), context, max_results, &cancel)
        })
        .await
        .map_err(|e| ToolFailure::failed(format!("搜索时出错：{e}")))??;

        Ok(render(&location, &pattern, &report))
    }
}

/// 一条通名。编译一次，对每个文件只做 regex 匹配。
pub(crate) struct Glob {
    re: Regex,
    /// 通名里没有 `/`：只匹配文件名（`*.rs`），否则匹配相对路径
    /// （`src/**/*.ts`）。两条规则分开是刻意的：`*.rs` 若按路径匹配，
    /// 子目录里的文件就全都匹配不上了。
    name_only: bool,
}

fn parse_globs(spec: &str) -> Result<Vec<Glob>, ToolFailure> {
    let mut out = Vec::new();
    for raw in spec.split(',') {
        let g = raw.trim().replace('\\', "/");
        if g.is_empty() {
            continue;
        }
        let name_only = !g.contains('/');
        let mut pat = String::from("^");
        let chars: Vec<char> = g.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '*' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                    pat.push_str(".*");
                    i += 2;
                    // `**/` 里的斜杠是可选的：`**/*.rs` 要能匹配根目录下的
                    // `a.rs`，也要能匹配 `src/a.rs`。
                    if i < chars.len() && chars[i] == '/' {
                        i += 1;
                    }
                    continue;
                }
                '*' => pat.push_str("[^/]*"),
                '?' => pat.push_str("[^/]"),
                c => pat.push_str(&regex::escape(&c.to_string())),
            }
            i += 1;
        }
        pat.push('$');
        let re = RegexBuilder::new(&pat)
            .case_insensitive(true)
            .build()
            .map_err(|e| {
                ToolFailure::failed(format!("glob「{g}」写得不对：{e}。比如 `*.rs`、`src/**/*.ts`。"))
            })?;
        out.push(Glob { re, name_only });
    }
    Ok(out)
}

impl Glob {
    fn matches(&self, rel: &str, name: &str) -> bool {
        self.re.is_match(if self.name_only { name } else { rel })
    }
}

/// 遍历为什么停下来的。每一种都要在输出里分开说。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// 匹配数到顶了
    Results,
    /// 目录项到顶了
    Visits,
    /// 读过的文件数到顶了
    Files,
    /// 读过的总字节到顶了
    Bytes,
    /// 输出快装不下了
    Output,
}

#[derive(Debug, Default)]
pub struct Report {
    /// 已经排好序、已经格式化成 `路径:行号: 内容` 的行。
    pub lines: Vec<String>,
    /// 匹配到多少行
    pub matches: usize,
    /// 有匹配的文件数
    pub files_matched: usize,
    /// 真正打开读过的文件数
    pub files_scanned: usize,
    /// 读过的字节数
    pub bytes_scanned: u64,
    /// 已经写进 `lines` 的字节数（含换行），用来封输出预算
    pub output_bytes: usize,
    /// 翻过的目录项
    pub visited: usize,
    pub stopped_by: Option<Stop>,
    /// 因为超过单个文件大小上限没搜的。
    pub skipped_large: usize,
    /// 打不开/读不了的。
    pub skipped_unreadable: usize,
    /// 看起来是二进制的。
    pub skipped_binary: usize,
    /// 编码识别也解不出来的。
    pub skipped_encoding: usize,
}

/// **同步**地搜。抽出来是为了能在测试里直接调。
pub(crate) fn walk(
    root: &Path,
    re: &Regex,
    globs: Option<&[Glob]>,
    context: usize,
    max_results: usize,
    cancel: &CancellationToken,
) -> Result<Report, ToolFailure> {
    let mut report = Report::default();
    let meta = std::fs::metadata(root).map_err(|e| {
        ToolFailure::failed(format!("看不了 {}：{}", display(root), e))
    })?;

    if meta.is_file() {
        let rel = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| display(root));
        let name = rel.clone();
        if globs.is_none_or(|gs| gs.iter().any(|g| g.matches(&rel, &name))) {
            scan_file(root, &rel, re, context, max_results, cancel, &mut report)?;
        }
        return Ok(report);
    }

    // 栈 + 每层排过序的目录项：结果顺序不跟着文件系统的返回顺序变。
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed(
                "用户中断了这次搜索。已经找到的部分不算数，需要的话重新搜一次。",
            ));
        }

        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            // 读不动（权限、占位符）就跳过，不让一个目录毁掉整次搜索
            Err(_) => continue,
        };
        let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());

        let mut subdirs = Vec::new();
        for entry in entries {
            if cancel.is_cancelled() {
                return Err(ToolFailure::failed("用户中断了这次搜索。"));
            }

            report.visited += 1;
            if report.visited > limits::SEARCH_VISIT {
                report.stopped_by = Some(Stop::Visits);
                break;
            }

            let name = entry.file_name().to_string_lossy().to_string();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                // 不跟符号链接：Windows 上少见，但一个指回上层的链接能转圈。
                continue;
            }
            if ft.is_dir() {
                if SKIP_DIRS.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                    continue;
                }
                subdirs.push(entry.path());
                continue;
            }
            if !ft.is_file() {
                continue;
            }

            let full = entry.path();
            let rel = full
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| display(&full));
            if let Some(gs) = globs
                && !gs.iter().any(|g| g.matches(&rel, &name))
            {
                continue;
            }

            scan_file(&full, &rel, re, context, max_results, cancel, &mut report)?;
            if report.stopped_by.is_some() {
                break;
            }
        }

        // 反过来压栈，弹出时才是字典序。
        for p in subdirs.into_iter().rev() {
            stack.push(p);
        }
        if report.stopped_by.is_some() {
            break;
        }
    }

    Ok(report)
}

fn scan_file(
    path: &Path,
    rel: &str,
    re: &Regex,
    context: usize,
    max_results: usize,
    cancel: &CancellationToken,
    report: &mut Report,
) -> Result<(), ToolFailure> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => {
            report.skipped_unreadable += 1;
            return Ok(());
        }
    };
    if meta.len() > limits::GREP_FILE_BYTES as u64 {
        report.skipped_large += 1;
        return Ok(());
    }

    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => {
            report.skipped_unreadable += 1;
            return Ok(());
        }
    };
    if cancel.is_cancelled() {
        return Err(ToolFailure::failed("用户中断了这次搜索。"));
    }

    // 二进制：整个文件里有 NUL 就不当文本读。以前只嗅前 8 KB，NUL 在后面的
    // 文件会被当文本扫，正则去碰那些字节没有意义。
    if bytes.iter().any(|b| *b == 0) {
        report.skipped_binary += 1;
        return Ok(());
    }

    report.files_scanned += 1;
    report.bytes_scanned += bytes.len() as u64;
    if report.files_scanned > limits::GREP_FILES {
        report.stopped_by = Some(Stop::Files);
        return Ok(());
    }
    if report.bytes_scanned > limits::GREP_SCAN_BYTES as u64 {
        report.stopped_by = Some(Stop::Bytes);
        return Ok(());
    }

    let Some(text) = decode(&bytes) else {
        report.skipped_encoding += 1;
        return Ok(());
    };
    let lines: Vec<&str> = text.lines().collect();

    let mut file_matches = 0usize;
    let mut last_emitted = 0usize;
    for (index, line) in lines.iter().enumerate() {
        if !re.is_match(line) {
            continue;
        }

        if file_matches == 0 {
            // 在可能因为上限提前返回之前记上：否则「找到 250 处匹配，分布在
            // 0 个文件里」——用户会以为结果坏了。
            report.files_matched += 1;
        }
        file_matches += 1;
        report.matches += 1;

        let start = index.saturating_sub(context);
        let end = (index + context + 1).min(lines.len());
        for (j, ctx_line) in lines.iter().enumerate().take(end).skip(start) {
            // 同一行只出一次：上下文范围会互相重叠。
            if j + 1 <= last_emitted {
                continue;
            }
            last_emitted = j + 1;
            let clipped = clip(ctx_line);
            let marker = if re.is_match(ctx_line) { ':' } else { '-' };
            let rendered = format!("{rel}{marker}{}{marker} {clipped}", j + 1);
            if report.lines.len() >= limits::GREP_OUTPUT_LINES
                || report.output_bytes + rendered.len() + 1 > limits::GREP_OUTPUT_BYTES
            {
                report.stopped_by = Some(Stop::Output);
                return Ok(());
            }
            report.output_bytes += rendered.len() + 1;
            report.lines.push(rendered);
        }

        if report.matches >= max_results {
            report.stopped_by = Some(Stop::Results);
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed("用户中断了这次搜索。"));
        }
    }

    Ok(())
}

/// 交给共享的编码识别；解不干净就跳过——猜错比跳过更糟。
fn decode(bytes: &[u8]) -> Option<String> {
    let decoded = crate::text_encoding::decode(bytes);
    if decoded.lossy {
        None
    } else {
        Some(decoded.text)
    }
}

fn clip(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    let mut out: String = line.chars().take(LINE_CHARS).collect();
    if line.chars().count() > LINE_CHARS {
        out.push('…');
    }
    out
}

pub fn render(location: &str, pattern: &str, r: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "在 {location} 下按内容搜「{pattern}」：\n"
    ));

    if r.matches == 0 {
        out.push_str(&format!(
            "**一处都没找到**（翻过 {} 个目录项，读了 {} 个文件、{}）。\
             可能是词不一样、大小写不对，或者它在被跳过的目录里（.git / node_modules / target 等）。\
             换一个更短的词再试；只想找文件名的话用 kivai_search_files。\n",
            r.visited,
            r.files_scanned,
            human_size(r.bytes_scanned)
        ));
    } else {
        out.push_str(&format!(
            "找到 {} 处匹配，分布在 {} 个文件里（读了 {} 个文件、{}）：\n",
            r.matches,
            r.files_matched,
            r.files_scanned,
            human_size(r.bytes_scanned)
        ));
        for line in &r.lines {
            out.push_str(line);
            out.push('\n');
        }
    }

    // 「0 个匹配」不等于「文件里都没有」：被大小/二进制/编码/权限挡掉的文件
    // 根本没搜。把数量说出来，模型才不会把不完整的结果当成结论。
    let skipped = r.skipped_large + r.skipped_unreadable + r.skipped_binary + r.skipped_encoding;
    if skipped > 0 {
        let mut parts = Vec::new();
        if r.skipped_large > 0 {
            parts.push(format!("{} 个超过单文件大小上限", r.skipped_large));
        }
        if r.skipped_binary > 0 {
            parts.push(format!("{} 个像二进制", r.skipped_binary));
        }
        if r.skipped_encoding > 0 {
            parts.push(format!("{} 个编码认不出", r.skipped_encoding));
        }
        if r.skipped_unreadable > 0 {
            parts.push(format!("{} 个读不了", r.skipped_unreadable));
        }
        out.push_str(&format!(
            "\n⚠️ **结果可能不全**：另外有 {skipped} 个文件没搜（{}）。\n",
            parts.join("、")
        ));
    }

    match r.stopped_by {
        Some(Stop::Results) => out.push_str(
            "\n⚠️ **结果没给全**：匹配数到上限了，后面还有。把 pattern 写具体、用 glob 限定文件，或者把 path 指到更小的目录。\n",
        ),
        Some(Stop::Visits) => out.push_str(&format!(
            "\n⚠️ **没搜完**：翻到 {} 个目录项就停了。指定一个更小的 path 再搜。\n",
            limits::SEARCH_VISIT
        )),
        Some(Stop::Files) => out.push_str(&format!(
            "\n⚠️ **没搜完**：读满 {} 个文件就停了。用 glob 或更小的 path 收窄。\n",
            limits::GREP_FILES
        )),
        Some(Stop::Bytes) => out.push_str(&format!(
            "\n⚠️ **没搜完**：读满 {} 就停了。用 glob 或更小的 path 收窄。\n",
            human_size(limits::GREP_SCAN_BYTES as u64)
        )),
        Some(Stop::Output) => out.push_str(&format!(
            "\n⚠️ **输出没给全**：结果太长，最多摆 {} 行。把 pattern 写具体，或者把 context 调小。\n",
            limits::GREP_OUTPUT_LINES
        )),
        None => {}
    }

    out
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
                "kivai-grep-{tag}-{}",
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
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(&p, body).unwrap();
            p
        }
        fn bytes(&self, rel: &str, body: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(&p, body).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn never() -> CancellationToken {
        CancellationToken::new()
    }

    fn ctx_of<'a>(ws: &'a Workspace) -> ToolCtx<'a> {
        ToolCtx::reading(ws, never())
    }

    #[tokio::test]
    async fn finds_matches_with_line_numbers_in_subdirs() {
        let tmp = TempDir::new("basic");
        tmp.file("src/a.rs", "fn main() {\n    todo!();\n}\n");
        tmp.file("src/b.rs", "// nothing\n");
        tmp.file("README.md", "main is here\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(&json!({ "pattern": "main" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("2 处匹配"), "{out}");
        assert!(out.contains("README.md:1: main is here"), "{out}");
        assert!(out.contains("src/a.rs:1: fn main() {"), "{out}");
        assert!(!out.contains("src/b.rs"), "{out}");
    }

    #[tokio::test]
    async fn case_insensitive_and_fixed_strings() {
        let tmp = TempDir::new("flags");
        tmp.file("a.txt", "Foo.bar(foo)\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(
                &json!({ "pattern": "foo\\.bar", "case_insensitive": true }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("1 处匹配"), "{out}");

        let out = Grep
            .run(
                &json!({ "pattern": "Foo.bar", "fixed_strings": true }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("1 处匹配"), "{out}");
    }

    #[tokio::test]
    async fn glob_limits_which_files_are_searched() {
        let tmp = TempDir::new("glob");
        tmp.file("src/a.rs", "needle\n");
        tmp.file("src/a.ts", "needle\n");
        tmp.file("docs/deep/b.md", "needle\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(
                &json!({ "pattern": "needle", "glob": "*.rs" }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("src/a.rs:1: needle"), "{out}");
        assert!(!out.contains("a.ts"), "{out}");

        let out = Grep
            .run(
                &json!({ "pattern": "needle", "glob": "docs/**/*.md" }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("docs/deep/b.md:1: needle"), "{out}");
    }

    #[tokio::test]
    async fn context_lines_use_dash_and_do_not_repeat() {
        let tmp = TempDir::new("context");
        tmp.file("a.txt", "one\ntwo\nthree\nfour\nfive\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(
                &json!({ "pattern": "three", "context": 1 }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("a.txt-2- two"), "{out}");
        assert!(out.contains("a.txt:3: three"), "{out}");
        assert!(out.contains("a.txt-4- four"), "{out}");
        assert_eq!(out.matches("two").count(), 1, "{out}");
    }

    #[tokio::test]
    async fn skips_binary_and_large_files() {
        let tmp = TempDir::new("binary");
        tmp.bytes("bin.dat", b"needle\0\0\0");
        tmp.file("ok.txt", "needle\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(&json!({ "pattern": "needle" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("ok.txt:1: needle"), "{out}");
        assert!(!out.contains("bin.dat"), "{out}");
        assert!(out.contains("1 个像二进制"), "跳过的文件得计数：{out}");
    }

    #[tokio::test]
    async fn zero_matches_still_says_how_many_files_were_skipped() {
        let tmp = TempDir::new("skipped-zero");
        tmp.bytes("bin.dat", b"nothing\0here");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = Grep
            .run(&json!({ "pattern": "needle" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("一处都没找到"), "{out}");
        assert!(out.contains("结果可能不全"), "{out}");
        assert!(out.contains("1 个像二进制"), "{out}");
    }

    #[tokio::test]
    async fn decodes_gbk() {
        let tmp = TempDir::new("gbk");
        let (encoded, _, had_errors) = encoding_rs::GBK.encode("中文内容\n");
        assert!(!had_errors);
        tmp.bytes("gbk.txt", &encoded);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(&json!({ "pattern": "中文" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("gbk.txt:1: 中文内容"), "{out}");
    }

    /// Big5 文本不能被 GB18030 硬解成「看起来有字」的错字再拿去匹配。
    #[tokio::test]
    async fn decodes_big5() {
        let tmp = TempDir::new("big5");
        let (encoded, _, had_errors) =
            encoding_rs::BIG5.encode("所以市面上支援Big5碼的軟件\n");
        assert!(!had_errors);
        tmp.bytes("big5.txt", &encoded);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(&json!({ "pattern": "支援Big5碼" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("big5.txt:1: 所以市面上支援Big5碼的軟件"), "{out}");
    }

    #[tokio::test]
    async fn invalid_regex_is_a_clear_failure() {
        let tmp = TempDir::new("badre");
        let ws = Workspace::new(&tmp.0).unwrap();
        let err = Grep
            .run(&json!({ "pattern": "(" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        let text = format!("{err:?}");
        assert!(text.contains("正则表达式写错了"), "{text}");
    }

    #[tokio::test]
    async fn stopping_at_max_results_says_so() {
        let tmp = TempDir::new("limit");
        tmp.file("a.txt", "hit\nhit\nhit\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = Grep
            .run(
                &json!({ "pattern": "hit", "max_results": 2 }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("找到 2 处匹配"), "{out}");
        assert!(out.contains("结果没给全"), "{out}");
    }

    #[test]
    fn glob_without_slash_matches_file_name() {
        let gs = parse_globs("*.rs").unwrap();
        assert!(gs[0].matches("src/deep/a.rs", "a.rs"));
        assert!(!gs[0].matches("src/deep/a.ts", "a.ts"));

        let gs = parse_globs("src/**/*.ts").unwrap();
        assert!(gs[0].matches("src/a.ts", "a.ts"));
        assert!(gs[0].matches("src/deep/a.ts", "a.ts"));
        assert!(!gs[0].matches("other/a.ts", "a.ts"));
    }

    /// 说明和参数 schema 每轮都付；这次压短了，用预算钉住。
    #[test]
    fn the_description_stays_within_budget() {
        let d = Grep.description();
        assert!(
            d.chars().count() <= 360,
            "说明长到 {} 字：{d}",
            d.chars().count()
        );
        let params = Grep.parameters();
        let chars: usize = params["properties"]
            .as_object()
            .expect("properties 必须是对象")
            .values()
            .filter_map(|p| p["description"].as_str())
            .map(|s| s.chars().count())
            .sum();
        assert!(chars <= 225, "参数说明合计 {chars} 字：{params}");
    }
}
