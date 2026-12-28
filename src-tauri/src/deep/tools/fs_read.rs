//! `kivai_read_file` —— 读一个文本文件的内容。
//!
//! ## 三个上限，各管一件事
//!
//! - **给模型的**最多 256 KB（[`limits::READ_BYTES`]）。这是真正要防的那个：
//!   一份 2 MB 的日志能一次把上下文打满，而用户看到的报错是服务商那句含糊的
//!   「超出上下文长度」，完全指不到真正的原因。
//! - **为了数行数的**最多扫 8 MB（[`SCAN_BYTES`]）。截断提示里要能说出
//!   「还有 47 行没给」，就得知道总行数。为这个把整个文件读进来是不行的
//!   （一个 2 GB 的日志会直接把内存吃掉），所以数到这个数就停，并**明说**
//!   总行数只是下限。
//! - **用来认二进制的**前 8 KB（[`SNIFF_BYTES`]）。
//!
//! ## 为什么 `from_line` 是必须的参数，不是可选的花样
//!
//! 截断提示如果只说「文件太大了」，模型能做的只有重试或者放弃，两种都不对。
//! 给了 `from_line`，提示里就能写「第 1–800 行给了你，还有 4200 行，用
//! from_line=801 接着看」——**截断才是可操作的**。这是「截断要明说」这条纪律
//! 从「说清楚」走到「说了有地方去」的那一步。

use super::fs_common;
use super::{Risk, Tool, ToolCtx, ToolLimits, arg_usize_opt, human_size, limits};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use crate::document::{self, Detected, DocumentKind, PagePolicy};
use crate::tokens::approx_tokens;
use crate::tools::read_state;
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// 数行数时最多扫多少字节。见模块文档。
const SCAN_BYTES: usize = 8 * 1024 * 1024;
/// 认二进制时看前多少字节。
const SNIFF_BYTES: usize = 8 * 1024;
/// 读盘的分块大小。分块不是为了省内存（反正有上限），是为了让取消检查点
/// 有机会落在**读的过程中**——一次 `read_to_end` 是没法中断的。
const CHUNK: usize = 64 * 1024;

/// `paths` 一次最多读几个文件。再多就该分两次：一次调用里塞十几个文件，
/// 结果必然被输出预算截断，反而让模型不知道哪些读到了。
const BATCH_MAX_FILES: usize = 8;
/// `paths` 模式下每个文件默认给多少行。和单文件模式不同：单文件可以是 2,000 行，
/// 多文件必须留出行数给后面的文件。
const BATCH_LINES_PER_FILE: usize = 300;
/// `paths` 模式的输出预算（约）。停在生成层的 8k token 之下，保证**所有已读到的
/// 文件都完整出现**，不被截断切掉最后一个文件的尾巴。
const BATCH_MAX_TOKENS: usize = 7_500;
/// `paths` 模式的总行数上限。生成层对 Read 结果只回灌 2,000 行，超了就从尾巴切，
/// 而「哪些没读」的提示正好在尾巴上。留出标题和空行的余量，别让生成层去截它。
const BATCH_MAX_LINES: usize = 1_800;

pub struct ReadFile;

#[async_trait::async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "kivai_read_file"
    }

    fn description(&self) -> &'static str {
        "读文本文件、文档或附件；读多个用 paths（最多 8 个）。\
         附件引用里的 attachment=\"id\" 是全文句柄（和 path/paths 二选一）。\
         默认读工作目录、MCP 源码目录和 mcp.json，完全权限任意位置。\
         行首 `NN | ` 是**行号**，不是内容——kivai_edit_file 的 old_text 别带它。\
         文档先抽文字；PDF 超过 10 页必须用 pages，每次最多 20 页。\
         一次最多 256 KB；更长时末尾说还剩多少行，用 from_line 接着读\
         （max_lines 只看一段）。同文件同行段没改过只回「没变」。\
         二进制看不了；文本自动识别 UTF-8/GBK/Big5 等常见编码。\
         **图片别用这个**，用 kivai_read_image（media 组，先 kivai_load）；目录用 kivai_list_dir。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要读的文件，相对或绝对路径都行。和 paths 二选一。"
                },
                "attachment": {
                    "type": "string",
                    "description": "读附件全文：填引用里的 attachment 值（如 \"f1a2\"）。\
                                   和 path/paths/pages 二选一。"
                },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": BATCH_MAX_FILES,
                    "description": "一次读多个（最多 8 个），和 path 二选一。\
                                   每个默认最多 300 行，到总输出上限会列出没读到的文件。"
                },
                "pages": {
                    "type": "string",
                    "description": "PDF 用：要读的页，如 \"1-5,8\"；超过 10 页必须给，每次最多 20 页。"
                },
                "from_line": {
                    "type": "integer",
                    "description": "从第几行开始（从 1 数）；接着被截断的地方读时用。默认第 1 行。"
                },
                "max_lines": {
                    "type": "integer",
                    "description": "最多给多少行；只看一段时配 from_line。\
                                   默认读到 256 KB，paths 下每个文件默认 300 行。"
                }
            }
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
            max_output_bytes: Some(limits::READ_BYTES),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let pages = pages_arg(args)?;
        // 0 或负数按 1 处理：模型给 `from_line: 0` 想要的显然是开头。
        let from_line = arg_usize_opt(args, "from_line").unwrap_or(1).max(1);
        // 0 当作「没给」：想看 0 行没有意义，实际想要的显然是「不限」。
        let max_lines = arg_usize_opt(args, "max_lines").filter(|n| *n > 0);

        // 附件引用和路径是两条完全不同的来源：附件正文在库里，路径读磁盘。
        // 混在一起（尤其是 pages）没有意义，直接说清楚，不猜。
        if let Some(id) = attachment_arg(args)? {
            let has_path = args.get("path").is_some_and(|v| !v.is_null());
            let has_paths = args.get("paths").is_some_and(|v| !v.is_null());
            if has_path || has_paths {
                return Err(ToolFailure::failed(
                    "attachment 和 path/paths 只能给一个：读附件用 attachment，读文件用 path。",
                ));
            }
            if pages.is_some() {
                return Err(ToolFailure::failed(
                    "attachment 不接受 pages：附件入库时已经抽成文字，用 from_line/max_lines 分页。",
                ));
            }
            return read_attachment(ctx, &id, from_line, max_lines);
        }

        let (targets, multi) = targets(args)?;
        if multi && pages.is_some() {
            return Err(ToolFailure::failed(
                "pages 只能和 path 一起用：批量读（paths）不接受页范围，分两次读。",
            ));
        }

        if !multi {
            return read_one(ctx, &targets[0], from_line, max_lines, pages.as_deref()).await;
        }

        // 多文件：每个文件默认只给 300 行，且总输出按 token 收口。**收口之后停**，
        // 不把最后一个文件切成半截——半截的两个文件比一个完整的更难用。没读到的
        // 在末尾列出来，模型下一轮接着读就行。
        let per_file = max_lines.unwrap_or(BATCH_LINES_PER_FILE);
        let mut out = String::new();
        let mut unread: Vec<&str> = Vec::new();
        let mut succeeded = 0usize;
        let mut first_denied: Option<ToolFailure> = None;
        for raw in &targets {
            if succeeded > 0
                && (approx_tokens(&out) >= BATCH_MAX_TOKENS || out.lines().count() >= BATCH_MAX_LINES)
            {
                unread.push(raw);
                continue;
            }
            let piece = match read_one(ctx, raw, from_line, Some(per_file), None).await {
                Ok(text) => {
                    succeeded += 1;
                    format!("## {raw}\n{text}")
                }
                Err(err) => {
                    // 全都被拒时整次调用仍然是 `Denied`（「别试了」），不能因为
                    // 走的是批量分支就降级成 `Failed`（「改改参数再试」）。
                    if matches!(err, ToolFailure::Denied(_)) && first_denied.is_none() {
                        first_denied = Some(err.clone());
                    }
                    format!("## {raw}\n读不了：{}", err.message())
                }
            };
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&piece);
        }

        if succeeded == 0 {
            return Err(first_denied.unwrap_or_else(|| ToolFailure::failed(out)));
        }
        if !unread.is_empty() {
            out.push_str(&format!(
                "\n本次输出到上限了，这些还没读：{}。\
                 再调一次（或单独用 path）继续。\n",
                unread.join("、")
            ));
        }
        Ok(out)
    }
}

/// 没有工作目录时唯一还挂着的本机读取工具：**只按引用读用户附件**。
///
/// 附件正文在数据库里、按会话隔离，读它不碰磁盘，所以不归工作目录管
/// （`is_local` 为假，`agent::run_tool` 不会因为没有工作目录拦它）。
/// 它会和完整的 [`ReadFile`] 共用同一个工具名，但两者不会同时进工具表：
/// 有工作目录时用 [`ReadFile`]（schema 里有 path/paths），没有时只挂这一个
/// （schema 里只有 attachment）。schema 和说明也不写 path，免得模型去试一个
/// 这一轮根本给不了的参数。
pub struct ReadAttachment;

#[async_trait::async_trait]
impl Tool for ReadAttachment {
    fn name(&self) -> &'static str {
        "kivai_read_file"
    }

    fn description(&self) -> &'static str {
        "按引用读取用户随消息附带的文本/文档附件（PDF、PPTX、DOCX、txt 等）。\
         把上下文里 attachment=\"id\" 的值填进来；返回带行号的全文，一次最多 256 KB，\
         用 from_line/max_lines 接着读。行首 `NN | ` 是行号，不是内容。\
         这一轮没有工作目录，磁盘上的文件、图片和目录都读不到。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "attachment": {
                    "type": "string",
                    "description": "附件引用里的 attachment 值（如 \"f1a2\"）。"
                },
                "from_line": {
                    "type": "integer",
                    "description": "从第几行开始（从 1 数）；接着被截断的地方读时用。默认第 1 行。"
                },
                "max_lines": {
                    "type": "integer",
                    "description": "最多给多少行；只看一段时配 from_line。默认读到 256 KB。"
                }
            },
            "required": ["attachment"]
        })
    }

    /// 不碰磁盘，也不归工作目录管。`run_tool` 正是靠这个标记放行它。
    fn is_local(&self) -> bool {
        false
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
            max_output_bytes: Some(limits::READ_BYTES),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let id = attachment_arg(args)?.ok_or_else(|| {
            ToolFailure::failed(
                "attachment 要填附件引用里的 id。这个工具这一轮只读附件，不读磁盘文件。",
            )
        })?;
        let from_line = arg_usize_opt(args, "from_line").unwrap_or(1).max(1);
        let max_lines = arg_usize_opt(args, "max_lines").filter(|n| *n > 0);
        read_attachment(ctx, &id, from_line, max_lines)
    }
}

/// 解析这次读哪些文件，以及是不是多文件模式。
///
/// `path` 和 `paths` 二选一。两个都给是模型没想清楚，直接说清楚，而不是悄悄
/// 挑一个——挑错了它会以为另一个也读了。
fn targets(args: &Value) -> Result<(Vec<String>, bool), ToolFailure> {
    let single = match args.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => Some(path.clone()),
        Some(_) => {
            return Err(ToolFailure::failed(
                "参数 path 要是一个字符串路径。",
            ))
        }
    };
    let multi = args.get("paths").filter(|v| !v.is_null());

    match (single, multi) {
        (Some(_), Some(_)) => Err(ToolFailure::failed(
            "path 和 paths 只能给一个：读一个文件用 path，读多个用 paths。",
        )),
        (Some(path), None) if path.trim().is_empty() => Err(ToolFailure::failed(
            "参数 path 是空的。要给一个具体文件，或者改用 kivai_list_dir 看目录。",
        )),
        (Some(path), None) => Ok((vec![path], false)),
        (None, Some(value)) => {
            let list = value.as_array().ok_or_else(|| {
                ToolFailure::failed("paths 要是一个路径数组，比如 [\"src/a.rs\", \"src/b.rs\"]。")
            })?;
            if list.is_empty() {
                return Err(ToolFailure::failed(
                    "paths 是空的，没有文件可读。给至少一个路径，或者改用 path。",
                ));
            }
            if list.len() > BATCH_MAX_FILES {
                return Err(ToolFailure::failed(format!(
                    "paths 一次最多 {BATCH_MAX_FILES} 个（这次给了 {} 个），分两次读。",
                    list.len()
                )));
            }
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                let path = item.as_str().filter(|p| !p.trim().is_empty()).ok_or_else(|| {
                    ToolFailure::failed("paths 里每一项都要是非空字符串。")
                })?;
                out.push(path.to_string());
            }
            Ok((out, true))
        }
        (None, None) => Err(ToolFailure::failed(
            "没给要读的文件：读一个用 path，读多个用 paths。",
        )),
    }
}

/// `pages` 参数：空串当没给，非字符串报清楚。
fn pages_arg(args: &Value) -> Result<Option<String>, ToolFailure> {
    match args.get("pages") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(ToolFailure::failed(
            "参数 pages 要是一个字符串，比如 \"1-5,8\"。",
        )),
    }
}

/// `attachment` 参数：空串当没给，非字符串报清楚。
fn attachment_arg(args: &Value) -> Result<Option<String>, ToolFailure> {
    match args.get("attachment") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(ToolFailure::failed(
            "参数 attachment 要是一个字符串，填附件引用里的 id。",
        )),
    }
}

/// 按会话附件引用读全文。正文已经在库里，这里不做磁盘访问。
///
/// 走和文件读取同一套 [`render`]：行号、`from_line`/`max_lines`、256 KB 预算
/// 全都一致，模型不用学第二种分页方式。`truncated` 是**入库时**的截断，必须
/// 明说——否则模型会把「库里只有这么多」当成文件本身只有这么多。
fn read_attachment(
    ctx: &ToolCtx<'_>,
    id: &str,
    from_line: usize,
    max_lines: Option<usize>,
) -> Result<String, ToolFailure> {
    let source = ctx.attachments.ok_or_else(|| {
        ToolFailure::failed(
            "这次对话没有可读的附件：attachment 只在深度AI 的会话里有效。\
             读工作目录里的文件请用 path。",
        )
    })?;
    let text = source.read(id)?.ok_or_else(|| {
        ToolFailure::failed(format!(
            "找不到附件「{id}」：可能不属于这个会话，或者已经被删了。"
        ))
    })?;

    let location = format!("附件：{}", text.name);
    let scanned = Scanned {
        bytes: text.content.into_bytes(),
        len: text.bytes,
        whole: true,
        binary: false,
        source_len: Some(text.bytes),
        note: Some(format!(
            "用户随消息附上的文件（{}，attachment=\"{id}\"）",
            text.mime
        )),
        resume_pages: None,
    };
    let mut out = render(&location, from_line, max_lines, &scanned)?;
    if text.truncated {
        out.push_str(
            "\n⚠️ 这份附件在入库时内容过长，只存了前面一部分；后面的内容已经不在库里，\
             工具也读不到。",
        );
    }
    Ok(out)
}

/// 读一个文件并排成给模型的文本。
async fn read_one(
    ctx: &ToolCtx<'_>,
    raw: &str,
    from_line: usize,
    max_lines: Option<usize>,
    pages: Option<&str>,
) -> Result<String, ToolFailure> {
    let file = fs_common::resolve_for_read(ctx, raw)?;
    let meta = std::fs::metadata(&file).map_err(|e| {
        ToolFailure::failed(format!("看不了 {}：{}", display(&file), e))
    })?;
    if meta.is_dir() {
        return Err(ToolFailure::failed(format!(
            "「{raw}」是一个目录，不是文件。要看它里面有什么请用 kivai_list_dir。"
        )));
    }

    let location = display(&file);
    let key = read_state::key(&file);
    let mtime_ms = mtime_of(&meta);

    // 文档先认出来，再走去重/文本读取。魔数不对的文档在这里断掉，绝不回落到
    // 「当二进制拒绝」或「当文本念」——坏文件不能进历史。
    match document::detect_path(&file)
        .map_err(|e| ToolFailure::failed(format!("看不了 {}：{}", display(&file), e)))?
    {
        Detected::Document(kind) => {
            return read_document(
                ctx, &file, &location, kind, pages, from_line, max_lines, meta.len(), mtime_ms,
            )
            .await;
        }
        Detected::Unsupported(err) => {
            return Err(ToolFailure::failed(format!("「{location}」{err}")));
        }
        Detected::NotDocument => {}
    }

    // 同样的路径、同样的行段、mtime 也没变：正文还在前面那次工具结果里，
    // 再发一遍整份正文只是重复计费。判据只看 mtime，读之前那次 stat 就够了
    // ——stat 比读盘早，文件若在中间被改，记下的 mtime 更旧，下一次不会误判。
    if let (Some(state), Some(mtime)) = (ctx.read_state, mtime_ms) {
        if state.unchanged(&key, mtime, from_line, max_lines) {
            state.refresh(&key);
            return Ok(unchanged_stub(&location, from_line, max_lines));
        }
    }

    let cancel = ctx.cancel.clone();
    let scanned = tokio::task::spawn_blocking(move || scan(&file, &cancel))
        .await
        .map_err(|e| ToolFailure::failed(format!("读文件时出错：{e}")))??;

    let out = render(&location, from_line, max_lines, &scanned)?;
    // 记下正文，供下次去重和压缩后重新摆进 system。只记成功的、真正给了正文的
    // 那几次；二进制、越界这些失败不记（下次还会照常报错）。
    if let (Some(state), Some(mtime)) = (ctx.read_state, mtime_ms) {
        if let Some(body) = file_body(&out) {
            state.record(&key, mtime, from_line, max_lines, body);
        }
    }
    Ok(out)
}

/// 读一份 PDF / PPTX / DOCX，抽成文字后走和文本同一套渲染。
///
/// **带 `pages` 时不参与去重**：不同页段抽出来的文字互相覆盖，会把「没变」判错；
/// 也不记录，免得按页结果把整份文档的记录顶掉。不带 `pages`（整份读）照常去重，
/// 压缩后的最近文件回摆也就自然生效。
#[allow(clippy::too_many_arguments)]
async fn read_document(
    ctx: &ToolCtx<'_>,
    file: &Path,
    location: &str,
    kind: DocumentKind,
    pages: Option<&str>,
    from_line: usize,
    max_lines: Option<usize>,
    source_len: u64,
    mtime_ms: Option<i64>,
) -> Result<String, ToolFailure> {
    let key = read_state::key(file);
    let dedup = pages.is_none();

    if dedup {
        if let (Some(state), Some(mtime)) = (ctx.read_state, mtime_ms) {
            if state.unchanged(&key, mtime, from_line, max_lines) {
                state.refresh(&key);
                return Ok(unchanged_stub(location, from_line, max_lines));
            }
        }
    }

    let extraction = document::extract_path(
        file.to_path_buf(),
        kind,
        pages.map(str::to_string),
        PagePolicy::Tool,
        document::Limits::TOOL,
        ctx.cancel.clone(),
        ctx.ocr.clone(),
    )
    .await
    .map_err(|e| ToolFailure::failed(format!("「{location}」{e}")))?;

    let scanned = Scanned {
        bytes: extraction.text.into_bytes(),
        len: source_len,
        whole: true,
        binary: false,
        source_len: Some(source_len),
        note: Some(extraction.note),
        resume_pages: pages.map(str::to_string),
    };

    let out = render(location, from_line, max_lines, &scanned)?;
    if dedup {
        if let (Some(state), Some(mtime)) = (ctx.read_state, mtime_ms) {
            if let Some(body) = file_body(&out) {
                state.record(&key, mtime, from_line, max_lines, body);
            }
        }
    }
    Ok(out)
}

/// 文件的修改时间，毫秒。拿不到时返回 `None`——去重自动关闭。
///
/// 用毫秒而不是纳秒：Windows 上 `modified()` 的精度本来就到不了纳秒，
/// 而比对只需要「两次 stat 相等/不等」。
fn mtime_of(meta: &std::fs::Metadata) -> Option<i64> {
    let t = meta.modified().ok()?;
    let d = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(d.as_millis()).ok()
}

/// 去重命中时回给模型的话。
///
/// 不能说「文件没变」就完：得指明**上次那次结果就是现在的正文**，否则模型
/// 会以为这次调用失败了。参数相同才会走到这里，所以模型想看别的行段本来就是
/// 另一次调用、会照常给正文。
fn unchanged_stub(location: &str, from_line: usize, max_lines: Option<usize>) -> String {
    let span = match max_lines {
        Some(n) => format!("从第 {from_line} 行起 {n} 行"),
        None => format!("从第 {from_line} 行起"),
    };
    format!(
        "文件：{location}\n这个文件自上次读取后没有改过，{span}的内容就是前面那次 \
         kivai_read_file 的结果，这里不重复了。"
    )
}

/// 从渲染好的输出里取出 `<file>` 里的正文。
///
/// 空文件没有 `<file>` 块（只有一句「这个文件是空的」），返回 `None`，不记。
fn file_body(rendered: &str) -> Option<&str> {
    let start = rendered.find("<file ")?;
    let start = start + rendered[start..].find('\n')? + 1;
    let end = start + rendered[start..].find("</file>")?;
    Some(&rendered[start..end])
}

/// 扫出来的原始字节 + 关于这个文件的几个事实。
pub struct Scanned {
    /// 最多 [`SCAN_BYTES`] 字节
    pub bytes: Vec<u8>,
    /// 文件系统报告的大小
    pub len: u64,
    /// 是不是把整个文件都扫进来了（用来判断「总行数」是确数还是下限）
    pub whole: bool,
    /// 前 [`SNIFF_BYTES`] 里有 NUL 字节 —— 当二进制处理
    pub binary: bool,
    /// 文档：原始文件大小（文本文件为 `None`）。`bytes` 是抽出来的文字，
    /// 报给用户的「大小」要看原文件。
    pub source_len: Option<u64>,
    /// 文档：来源说明，显示在 `<file>` 之外，不进出重记录。
    pub note: Option<String>,
    /// 文档：按页读时要重复的 `pages`，截断提示里要告诉模型。
    pub resume_pages: Option<String>,
}

/// 手写而不是 `derive`：自动生成的 Debug 会把最多 8 MB 的字节数组原样打出来，
/// 一个失败的断言能刷满整个终端，反而看不见错在哪。这里只打摘要。
impl std::fmt::Debug for Scanned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scanned")
            .field("bytes", &format!("{} 字节", self.bytes.len()))
            .field("len", &self.len)
            .field("whole", &self.whole)
            .field("binary", &self.binary)
            .field("source_len", &self.source_len)
            .field("note", &self.note)
            .field("resume_pages", &self.resume_pages)
            .finish()
    }
}

/// **同步**地读一个文件。抽出来是为了能在测试里直接调。
pub fn scan(path: &Path, cancel: &CancellationToken) -> Result<Scanned, ToolFailure> {
    let meta = std::fs::metadata(path).map_err(|e| {
        ToolFailure::failed(format!("看不了 {}：{}", display(path), e))
    })?;
    let len = meta.len();

    let mut f = std::fs::File::open(path).map_err(|e| {
        ToolFailure::failed(format!("打不开 {}：{}", display(path), e))
    })?;

    let mut bytes = Vec::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        // 检查点必须在读的过程中，不能只在调用方 select 掉 future——
        // select 只是放手，这里会一直读到有上限为止。
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed(
                "用户中断了这次读文件。已经读到的部分不算数，需要的话重新调一次。",
            ));
        }
        if bytes.len() >= SCAN_BYTES {
            break;
        }
        let want = CHUNK.min(SCAN_BYTES - bytes.len());
        let n = f.read(&mut buf[..want]).map_err(|e| {
            ToolFailure::failed(format!("读 {} 时出错：{}", display(path), e))
        })?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }

    // `len` 是文件系统报的大小，`bytes.len()` 是我们真读到的。两者相等才算读全了。
    // 不用 `>=`：读到一半文件被人追加了的话，`bytes.len() < len` 仍然成立，
    // 于是否掉「读全了」这个结论——那是保守的方向，对。
    let whole = bytes.len() as u64 == len;
    // NUL 字节是最可靠的二进制信号：文本文件（任何常见编码）里都不该有。
    // UTF-16 的 BOM 是唯一例外——它后面每个 ASCII 字符都夹着一个 0x00；
    // 编码识别会把正文解回 UTF-8，所以这里不能把它当成二进制。
    let utf16_bom = bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]);
    let binary = !utf16_bom
        && bytes[..bytes.len().min(SNIFF_BYTES)]
            .iter()
            .any(|b| *b == 0);

    Ok(Scanned {
        bytes,
        len,
        whole,
        binary,
        source_len: None,
        note: None,
        resume_pages: None,
    })
}

/// 报给用户看的「大小」：文档报原文件，文本报扫到的字节数。
fn display_len(s: &Scanned) -> u64 {
    s.source_len.unwrap_or(s.len)
}

/// 分页读的文档被截断时，提醒模型续读要重复 `pages`。
fn pages_hint(s: &Scanned) -> String {
    match &s.resume_pages {
        Some(pages) => format!(
            "（PDF 续读：pages 继续用 \"{pages}\"；from_line 是提取文字里的行号。）"
        ),
        None => String::new(),
    }
}

/// 排成人（和模型）都看得懂的样子。
///
/// `max_lines` 是这次最多给多少行。它和 256 KB 的字节预算各管一边：
/// 行数限制让模型能「只读要改的那一段」，字节预算防的是一次把上下文打满。
pub fn render(
    location: &str,
    from_line: usize,
    max_lines: Option<usize>,
    s: &Scanned,
) -> Result<String, ToolFailure> {
    if s.binary {
        return Err(ToolFailure::failed(format!(
            "「{location}」看起来是二进制文件（{}），不是文本也不是 PDF/PPTX/DOCX，\
             读出来不会是有意义的文本，我不念了。",
            human_size(s.len)
        )));
    }

    // 编码识别在 `text_encoding` 里（UTF-8 → chardetng → CJK 候选集）。
    // 解不干净时**必须提示**：不提示的话模型会把 `�` 当成文件里真的写着，
    // 然后基于它编出结论。
    let crate::text_encoding::Decoded {
        text,
        encoding,
        lossy,
    } = crate::text_encoding::decode(&s.bytes);

    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = from_line - 1;

    // 空文件必须**排在下面那个越界检查前面**：0 行的文件上 `start >= total`
    // 也成立，会落进「你要从第 1 行开始，那里没有东西」——那句话是给
    // 「要的行号太靠后」准备的，对一个空文件说是误导（听起来像文件里有东西、
    // 只是位置不对）。这条是被一条测试抓出来的，别把顺序换回去。
    if total == 0 {
        return Ok(format!(
            "文件：{location}\n大小：{}　总行数：0\n（这个文件是空的）\n",
            human_size(display_len(s)),
        ));
    }

    if start >= total {
        // 行数不够，分两种说法：真读全了 vs 根本没扫到那儿。
        // 混成一句的话，模型会以为文件只有这么长而放弃——其实往后还有。
        return Err(ToolFailure::failed(if s.whole {
            format!(
                "「{location}」只有 {total} 行，你要从第 {from_line} 行开始，那里没有东西。"
            )
        } else {
            format!(
                "「{location}」有 {}，我只扫了前面 {} 来数行数（约 {total} 行），\
                 你要的第 {from_line} 行在那之后，我够不到。",
                human_size(s.len),
                human_size(SCAN_BYTES as u64),
            )
        }));
    }

    let width = total.to_string().len();
    let mut body = String::new();
    let mut given = 0usize;
    // 第一行本身就超过正文预算时，切一截给它。否则 `given` 会是 0、提示又会让人
    // 从同一个行号重试，模型就卡在这一行上出不来。
    let mut clipped_line = None;
    for (i, line) in lines.iter().enumerate().skip(start) {
        // 行数先到就先停。字节预算仍然兜底，防止一行就超过 256 KB。
        if max_lines.is_some_and(|n| given >= n) {
            break;
        }
        let piece = format!("{:>width$} | {line}\n", i + 1);
        // 预算卡在**正文**上，不卡表头：表头就那两行，为它省字节没有意义。
        if body.len() + piece.len() > limits::READ_BYTES {
            if body.is_empty() {
                // 给后面的说明留一点位置，别让这一行把整份输出撑爆。
                let budget = limits::READ_BYTES.saturating_sub(80);
                let mut cut = String::new();
                for ch in line.chars() {
                    if cut.len() + ch.len_utf8() > budget {
                        break;
                    }
                    cut.push(ch);
                }
                body.push_str(&format!(
                    "{:>width$} | {cut}…〔这一行超过单次读取上限，后面截掉了〕\n",
                    i + 1
                ));
                given = 1;
                clipped_line = Some(i + 1);
            }
            break;
        }
        body.push_str(&piece);
        given += 1;
    }
    let next = start + given + 1;

    let mut out = String::new();
    out.push_str(&format!("文件：{location}\n"));
    out.push_str(&format!(
        "大小：{}　总行数：{}{}\n",
        human_size(display_len(s)),
        total,
        if s.whole { "" } else { "（下限，见末尾）" }
    ));
    // 文档的来源说明放在 <file> 外面：它是「这份文字怎么来的」，不是正文。
    if let Some(note) = &s.note {
        out.push_str(&format!("来源：{note}\n"));
    }
    // 自动识别出的非 UTF-8 编码也放在 <file> 外面，同样属于来源信息。
    if let Some(enc) = encoding {
        out.push_str(&format!("编码：{enc}（自动识别）\n"));
    }
    if lossy {
        out.push_str(
            "⚠️ 这个文件的编码没能完全识别（试过 UTF-8 / GB18030 / Big5 / Shift_JIS 等），\
             下面有一些坏字节显示成了替换字符 `�`（U+FFFD）；\
             它们**不是文件里本来的字符**。\n",
        );
    }

    let truncated = given < total - start;
    out.push_str(&format!(
        "<file path=\"{location}\"{}>\n",
        if truncated { " truncated=\"true\"" } else { "" }
    ));
    out.push_str(&body);
    out.push_str("</file>\n");

    if let Some(line_no) = clipped_line {
        out.push_str(&format!(
            "\n⚠️ 第 {line_no} 行本身就超过单次读取上限，上面只给了开头。\
             要看这一行的其余部分，用 kivai_grep 搜关键词；要看后面的行，\
             用 from_line={next} 再调一次。{}",
            pages_hint(s),
        ));
    } else if truncated {
        out.push_str(&format!(
            "\n⚠️ 这里**没有给完**：给的是第 {}–{} 行，还有 {} 行没给。\
             接着看用 from_line={next} 再调一次。{}",
            start + 1,
            start + given,
            total - start - given,
            pages_hint(s),
        ));
    }
    if !s.whole {
        out.push_str(&format!(
            "\n⚠️ 这个文件有 {}，为了数行数我只扫了前面 {}，\
             所以上面的「总行数」是**下限**而不是确数，往后还有内容我够不到。",
            human_size(s.len),
            human_size(SCAN_BYTES as u64),
        ));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use crate::document::make_test_pdf;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-read-{tag}-{}",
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

    /// 一条假附件：「f1」有正文，别的 id 查不到。
    struct OneAttachment;

    impl crate::tools::AttachmentSource for OneAttachment {
        fn read(
            &self,
            id: &str,
        ) -> Result<Option<crate::tools::AttachmentText>, ToolFailure> {
            if id != "f1" {
                return Ok(None);
            }
            Ok(Some(crate::tools::AttachmentText {
                name: "report.pdf".into(),
                mime: "text/plain; charset=utf-8".into(),
                bytes: 900,
                truncated: false,
                content: "第一行\n第二行\n第三行".into(),
            }))
        }
    }

    /// 附件按引用读：走同一套行号和 `from_line`，不用学第二种分页方式。
    #[tokio::test]
    async fn attachment_is_read_by_reference_with_line_numbers() {
        let tmp = TempDir::new("attachment-read");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = ReadFile
            .run(
                &serde_json::json!({ "attachment": "f1" }),
                &ctx_of(&ws).with_attachments(&OneAttachment),
            )
            .await
            .unwrap();
        assert!(out.contains("附件：report.pdf"), "{out}");
        assert!(out.contains("1 | 第一行"), "{out}");
        assert!(out.contains("attachment=\"f1\""), "{out}");
        assert!(out.contains("900 B"), "大小报原文件：{out}");

        // 同一个句柄也能用 from_line 续读。
        let tail = ReadFile
            .run(
                &serde_json::json!({ "attachment": "f1", "from_line": 3 }),
                &ctx_of(&ws).with_attachments(&OneAttachment),
            )
            .await
            .unwrap();
        assert!(tail.contains("3 | 第三行"), "{tail}");
        assert!(!tail.contains("1 | 第一行"), "{tail}");
    }

    #[tokio::test]
    async fn attachment_cannot_be_mixed_with_paths() {
        let tmp = TempDir::new("attachment-mixed");
        tmp.file("a.txt", "x\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "attachment": "f1", "path": "a.txt" }),
                &ctx_of(&ws).with_attachments(&OneAttachment),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("只能给一个"), "{}", e.message());
    }

    #[tokio::test]
    async fn unknown_attachment_is_a_readable_error() {
        let tmp = TempDir::new("attachment-missing");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "attachment": "nope" }),
                &ctx_of(&ws).with_attachments(&OneAttachment),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("找不到附件"), "{}", e.message());
    }

    #[tokio::test]
    async fn attachment_without_a_session_source_is_refused() {
        let tmp = TempDir::new("attachment-no-source");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "attachment": "f1" }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("深度AI"), "{}", e.message());
    }

    /// 没有工作目录时的那份瘦工具：只认 attachment，读得到正文，也照样能续读。
    #[tokio::test]
    async fn attachment_reader_works_without_a_workspace() {
        let ctx = ToolCtx::without_workspace(never()).with_attachments(&OneAttachment);
        assert!(ctx.workspace.is_none(), "测的是没有工作目录那一档");
        let out = ReadAttachment
            .run(&serde_json::json!({ "attachment": "f1" }), &ctx)
            .await
            .unwrap();
        assert!(out.contains("附件：report.pdf"), "{out}");
        assert!(out.contains("1 | 第一行"), "{out}");

        let tail = ReadAttachment
            .run(
                &serde_json::json!({ "attachment": "f1", "from_line": 3 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(tail.contains("3 | 第三行"), "{tail}");
        assert!(!tail.contains("1 | 第一行"), "{tail}");
    }

    /// 它不归工作目录管（`run_tool` 靠这个标记放行），schema 里也不该有 path——
    /// 这一轮给了也用不了。
    #[test]
    fn attachment_reader_is_not_a_local_tool() {
        assert!(!ReadAttachment.is_local());
        assert_eq!(
            ReadAttachment.required_mode(),
            crate::permission::PermissionMode::ReadOnly
        );
        let params = ReadAttachment.parameters();
        assert!(params["properties"].get("path").is_none(), "{params}");
        assert!(params["properties"].get("paths").is_none(), "{params}");
        assert!(params["properties"].get("attachment").is_some(), "{params}");
        assert_eq!(params["required"], serde_json::json!(["attachment"]));
    }

    /// 忘了填 attachment：说清楚这个工具这一轮只读附件，别让模型去猜路径。
    #[tokio::test]
    async fn attachment_reader_refuses_a_call_without_a_reference() {
        let ctx = ToolCtx::without_workspace(never()).with_attachments(&OneAttachment);
        let e = ReadAttachment
            .run(&serde_json::json!({}), &ctx)
            .await
            .unwrap_err();
        assert!(e.message().contains("attachment"), "{}", e.message());
        assert!(e.message().contains("不读磁盘文件"), "{}", e.message());
    }

    #[tokio::test]
    async fn reads_a_small_file_with_line_numbers() {
        let tmp = TempDir::new("small");
        tmp.file("a.txt", "第一行\n第二行\n第三行\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx_of(&ws))
            .await
            .unwrap();

        assert!(out.contains("1 | 第一行"), "{out}");
        assert!(out.contains("3 | 第三行"), "{out}");
        assert!(!out.contains("没有给完"), "整份都给了就不该说截断：{out}");
        assert!(!out.contains("truncated"), "{out}");
    }

    /// 行号要标出来，`from_line` 才是可用的——模型得知道「该从第几行接着读」。
    #[tokio::test]
    async fn from_line_continues_where_it_left_off() {
        let tmp = TempDir::new("from");
        let body: String = (1..=10).map(|i| format!("第{i}行\n")).collect();
        tmp.file("a.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt", "from_line": 8 }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("8 | 第8行"), "{out}");
        assert!(!out.contains("7 | 第7行"), "第 8 行之前的都不该出现：{out}");
    }

    /// `from_line` + `max_lines` 只给要的那一段，并说清下一段从哪读。
    #[tokio::test]
    async fn from_line_and_max_lines_read_only_the_wanted_segment() {
        let tmp = TempDir::new("segment");
        let body: String = (1..=100).map(|i| format!("第{i}行\n")).collect();
        tmp.file("a.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt", "from_line": 31, "max_lines": 5 }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("31 | 第31行"), "{out}");
        assert!(out.contains("35 | 第35行"), "{out}");
        assert!(!out.contains("30 | 第30行"), "起始行之前的不该出现：{out}");
        assert!(!out.contains("36 | 第36行"), "超出 max_lines 的不该出现：{out}");
        assert!(out.contains("还有 65 行没给"), "要说清还剩多少：{out}");
        assert!(out.contains("from_line=36"), "要给出下一段入口：{out}");
    }

    /// 越界的 `from_line` 要说清「是文件没这么长」，而不是含糊的失败。
    #[tokio::test]
    async fn from_line_beyond_the_end_says_how_long_the_file_is() {
        let tmp = TempDir::new("beyond");
        tmp.file("a.txt", "一\n二\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt", "from_line": 99 }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("只有 2 行"), "{}", e.message());
    }

    /// 超大文件被截断时，提示里必须**同时**有「还有 N 行没给」和「从第几行接着读」。
    ///
    /// 只说了前一半的话，模型知道东西还在却不知怎么拿——它只能重试或者放弃，
    /// 两种都不对。
    #[tokio::test]
    async fn a_huge_file_says_how_many_lines_are_left_and_where_to_resume() {
        let tmp = TempDir::new("huge");
        // 每行 100 字节上下，凑出远超 256 KB 的内容
        let line = "x".repeat(99);
        let body: String = (1..=8000).map(|i| format!("{line}{i}\n")).collect();
        tmp.file("big.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(&serde_json::json!({ "path": "big.txt" }), &ctx_of(&ws))
            .await
            .unwrap();

        assert!(out.contains("没有给完"), "{out}");
        assert!(out.contains("还有"), "要说清还有多少：{out}");
        assert!(
            out.contains("from_line="),
            "要给出接着读的入口，截断才是可操作的：{out}"
        );
        assert!(out.contains(r#"truncated="true""#), "{out}");
        // 256 KB / 每行约 106 字节 ≈ 2400 行，给出去的不该超过 2600 行。
        let body_part = out.split("<file").nth(1).unwrap();
        assert!(
            body_part.lines().count() < 2700,
            "给出去的行数要卡在字节预算上"
        );
    }

    /// 二进制文件要**拒绝**，不能把一堆乱码塞进上下文。
    #[tokio::test]
    async fn binary_files_are_refused() {
        let tmp = TempDir::new("binary");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0u8; 64]); // NUL 字节
        bytes.extend_from_slice(&[0xff; 128]);
        tmp.bytes("a.png", &bytes);
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = ReadFile
            .run(&serde_json::json!({ "path": "a.png" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("二进制"), "{}", e.message());
    }

    /// 非 UTF-8 的文本不能拒（GBK 文件在中文 Windows 上太常见），
    /// 而且现在要能**解对**，不能只是提示一句乱码。
    #[tokio::test]
    async fn gbk_text_is_decoded_and_marked() {
        let tmp = TempDir::new("gbk");
        // 「中文」两个字的 GBK 编码，不是合法 UTF-8
        tmp.bytes("a.txt", &[0xd6u8, 0xd0, 0xce, 0xc4, b'\n']);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx_of(&ws))
            .await
            .expect("GBK 文本不该被拒");
        assert!(out.contains("编码：GBK（自动识别）"), "{out}");
        assert!(out.contains("中文"), "{out}");
        assert!(!out.contains('�'), "解对了就不该有替换字符：{out}");
    }

    /// Big5 的繁体文本必须按 Big5 解，不能落到 GBK/GB18030 硬解——那条路
    /// 不报错，只会吐出私用区字符和碰巧成真字的错字。
    #[tokio::test]
    async fn big5_text_is_decoded_not_hard_decoded_as_gbk() {
        let tmp = TempDir::new("big5");
        let text = "所以市面上支援Big5碼的軟件，大部分都會先把檔案轉成Unicode再處理。\n";
        let (bytes, _, had_errors) = encoding_rs::BIG5.encode(text);
        assert!(!had_errors);
        tmp.bytes("a.txt", &bytes);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("编码：Big5（自动识别）"), "{out}");
        assert!(out.contains("支援Big5碼的軟件"), "{out}");
        assert!(!out.contains('�'), "{out}");
    }

    #[tokio::test]
    async fn shift_jis_text_is_decoded_and_marked() {
        let tmp = TempDir::new("shiftjis");
        let text = "吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。\
                    何でも薄暗いじめじめした所でニャーニャー泣いていた事だけは記憶している。\n";
        let (bytes, _, had_errors) = encoding_rs::SHIFT_JIS.encode(text);
        assert!(!had_errors);
        tmp.bytes("a.txt", &bytes);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("编码：Shift_JIS（自动识别）"), "{out}");
        assert!(out.contains("吾輩は猫である"), "{out}");
        assert!(!out.contains('�'), "{out}");
    }

    /// 编码识别也救不回来的字节，提示必须说清是替换字符（`�`），
    /// 不是文件里真的写着问号。
    #[tokio::test]
    async fn undecodable_text_is_flagged_as_replacement_char() {
        let tmp = TempDir::new("lossy");
        tmp.bytes("a.txt", &[0x81u8, b'\n']);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("替换字符"), "{out}");
        assert!(out.contains('�'), "{out}");
    }

    /// 空文件要有明确说法。只给一个空壳的话模型会以为调用失败了。
    #[tokio::test]
    async fn an_empty_file_says_so() {
        let tmp = TempDir::new("empty");
        tmp.file("a.txt", "");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("空的"), "{out}");
    }

    #[tokio::test]
    async fn a_dir_path_points_at_list_dir_instead() {
        let tmp = TempDir::new("dir");
        std::fs::create_dir_all(tmp.0.join("sub")).unwrap();
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(&serde_json::json!({ "path": "sub" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("kivai_list_dir"), "{}", e.message());
    }

    #[tokio::test]
    async fn missing_path_argument_is_a_readable_error() {
        let tmp = TempDir::new("noarg");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(&serde_json::json!({}), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("path"), "{}", e.message());
    }

    /// 逃逸要变成 `Denied`（策略挡下的），不是 `Failed`。
    #[tokio::test]
    async fn escaping_the_workspace_is_denied() {
        let tmp = TempDir::new("escape");
        let inner = tmp.0.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(tmp.0.join("secret.txt"), "不该被读到").unwrap();
        let ws = Workspace::new(&inner).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "path": "../secret.txt" }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
    }

    /// 第一行就超过正文预算时，切一截并指向下一行；不能给 0 行还建议同一行重试。
    #[tokio::test]
    async fn an_overlong_first_line_is_clipped_and_points_at_the_next_one() {
        let tmp = TempDir::new("longline");
        let body = format!("{}\nsecond\n", "x".repeat(limits::READ_BYTES + 100));
        tmp.file("long.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = ReadFile
            .run(&serde_json::json!({ "path": "long.txt" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("超过单次读取上限"), "{out}");
        assert!(out.contains("from_line=2"), "不能建议从同一行再来一次：{out}");
        assert!(out.contains("后面截掉了"), "{out}");
    }

    /// `paths` 一次给多个文件：每个都带标题，分开看不会串。
    #[tokio::test]
    async fn paths_reads_several_files_in_one_call() {
        let tmp = TempDir::new("batch");
        tmp.file("a.txt", "甲\n");
        tmp.file("b.txt", "乙\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(
                &serde_json::json!({ "paths": ["a.txt", "b.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();

        assert!(out.starts_with("## a.txt\n"), "{out}");
        assert!(out.contains("## b.txt\n"), "{out}");
        assert!(out.contains("1 | 甲"), "{out}");
        assert!(out.contains("1 | 乙"), "{out}");
    }

    /// 一个文件没找到，不能把其他读到的也一起作废——模型下一轮只需要补那一个。
    #[tokio::test]
    async fn a_missing_file_does_not_hide_the_others() {
        let tmp = TempDir::new("batch-miss");
        tmp.file("ok.txt", "在\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(
                &serde_json::json!({ "paths": ["ok.txt", "nope.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();

        assert!(out.contains("1 | 在"), "{out}");
        assert!(out.contains("## nope.txt\n读不了："), "{out}");
        // 错误里带同目录清单，模型不用再单独列一次目录。
        assert!(out.contains("同一目录下有"), "{out}");
        assert!(out.contains("ok.txt"), "{out}");
    }

    #[tokio::test]
    async fn all_missing_paths_fail_together() {
        let tmp = TempDir::new("batch-none");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "paths": ["a.txt", "b.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("## a.txt"), "{}", e.message());
        assert!(e.message().contains("## b.txt"), "{}", e.message());
    }

    /// 全都没权限时，批量分支也得是 `Denied`——「别试了」不能降成「改参数再试」。
    #[tokio::test]
    async fn all_denied_paths_stay_denied_in_batch_mode() {
        let tmp = TempDir::new("batch-denied");
        let inner = tmp.0.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(tmp.0.join("secret.txt"), "x").unwrap();
        let ws = Workspace::new(&inner).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "paths": ["../secret.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
    }

    #[tokio::test]
    async fn path_and_paths_cannot_be_used_together() {
        let tmp = TempDir::new("batch-both");
        tmp.file("a.txt", "x\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt", "paths": ["a.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("只能给一个"), "{}", e.message());
    }

    #[tokio::test]
    async fn empty_or_oversized_paths_are_refused() {
        let tmp = TempDir::new("batch-bad");
        let ws = Workspace::new(&tmp.0).unwrap();
        let empty = ReadFile
            .run(&serde_json::json!({ "paths": [] }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(empty.message().contains("空的"), "{}", empty.message());

        let blank = ReadFile
            .run(&serde_json::json!({ "paths": [""] }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(blank.message().contains("非空"), "{}", blank.message());

        let many: Vec<String> = (0..BATCH_MAX_FILES + 1)
            .map(|i| format!("f{i}.txt"))
            .collect();
        let too_many = ReadFile
            .run(&serde_json::json!({ "paths": many }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(too_many.message().contains("最多"), "{}", too_many.message());
    }

    /// 多文件默认每个 300 行：一个长文件不能把后面的文件挤掉。
    #[tokio::test]
    async fn batch_defaults_to_300_lines_per_file() {
        let tmp = TempDir::new("batch-lines");
        let body: String = (1..=1000).map(|i| format!("第{i}行\n")).collect();
        tmp.file("long.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(
                &serde_json::json!({ "paths": ["long.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("300 | 第300行"), "{out}");
        assert!(!out.contains("301 | 第301行"), "多文件默认只给 300 行：{out}");
        assert!(out.contains("from_line=301"), "{out}");
    }

    /// 输出到预算就停，剩下的**列出来**——不切成半截，也不假装读完了。
    #[tokio::test]
    async fn batch_stops_at_the_budget_and_lists_unread_files() {
        let tmp = TempDir::new("batch-budget");
        let body: String = (1..=300)
            .map(|i| format!("{}第{i}行\n", "内容".repeat(60)))
            .collect();
        tmp.file("a.txt", &body);
        tmp.file("b.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = ReadFile
            .run(
                &serde_json::json!({ "paths": ["a.txt", "b.txt"] }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("## a.txt"), "{out}");
        assert!(!out.contains("## b.txt"), "预算到了就不该再读：{out}");
        assert!(out.contains("这些还没读：b.txt"), "{out}");
    }

    /// 同样的文件、同样的行段、文件没改过：第二次只回一句「没变」，正文不再发。
    #[tokio::test]
    async fn an_unchanged_file_read_again_returns_only_a_stub() {
        let tmp = TempDir::new("dedup");
        tmp.file("a.txt", "第一行\n第二行\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let state = crate::tools::read_state::ReadState::new();

        let first = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt" }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        assert!(first.contains("1 | 第一行"), "{first}");

        let second = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt" }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        assert!(second.contains("没有改过"), "{second}");
        assert!(
            !second.contains("第一行"),
            "正文不该再发一遍：{second}"
        );
    }

    /// 行段不一样就是另一次读取，照常给正文——去重只认「完全同参数」。
    #[tokio::test]
    async fn a_different_line_range_is_not_deduped() {
        let tmp = TempDir::new("dedup-range");
        tmp.file("a.txt", "一\n二\n三\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let state = crate::tools::read_state::ReadState::new();

        ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt" }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        let out = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt", "from_line": 2, "max_lines": 1 }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        assert!(out.contains("2 | 二"), "{out}");
    }

    /// 压缩会把「正文还在上下文里」这个前提作废：再读要重新给全文。
    #[tokio::test]
    async fn a_stale_entry_returns_the_body_again() {
        let tmp = TempDir::new("dedup-stale");
        tmp.file("a.txt", "正文一行\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let state = crate::tools::read_state::ReadState::new();

        ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt" }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        state.mark_all_stale();
        let out = ReadFile
            .run(
                &serde_json::json!({ "path": "a.txt" }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        assert!(out.contains("1 | 正文一行"), "{out}");
    }

    /// 取消要真的从读盘循环里出去。
    #[test]
    fn cancellation_stops_the_read() {
        let tmp = TempDir::new("cancel");
        tmp.file("a.txt", &"x\n".repeat(1000));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let e = scan(&tmp.0.join("a.txt"), &cancel).unwrap_err();
        assert!(e.message().contains("中断"), "{}", e.message());
    }

    /// `pages` 只能和单个 `path` 一起用：批量读没有唯一的页段。
    #[tokio::test]
    async fn pages_is_rejected_for_batch_reads() {
        let tmp = TempDir::new("pages-batch");
        tmp.file("a.txt", "x\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ReadFile
            .run(
                &serde_json::json!({ "paths": ["a.txt"], "pages": "1-2" }),
                &ctx_of(&ws),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("pages 只能和 path"), "{}", e.message());
    }

    /// PDF 走抽取：行号给的是抽取文字的行号，来源说明在 `<file>` 外。
    #[tokio::test]
    async fn pdf_is_read_as_extracted_text() {
        let tmp = TempDir::new("pdf");
        tmp.bytes("a.pdf", &make_test_pdf(&["Alpha", "Beta"]));
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = ReadFile
            .run(&serde_json::json!({ "path": "a.pdf" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("2 | Alpha"), "{out}");
        // 两页之间有一个空行（抽取时插的分隔），所以 Beta 在第 5 行。
        assert!(out.contains("5 | Beta"), "{out}");
        assert!(out.contains("来源：PDF｜共 2 页｜仅文字"), "{out}");
    }

    /// 超过 10 页必须显式给 pages；给了就只抽那几页。
    #[tokio::test]
    async fn long_pdf_requires_pages() {
        let tmp = TempDir::new("pdf-long");
        let texts: Vec<String> = (1..=11).map(|n| format!("Page text {n}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        tmp.bytes("a.pdf", &make_test_pdf(&refs));
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = ReadFile
            .run(&serde_json::json!({ "path": "a.pdf" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("pages"), "{}", e.message());

        let out = ReadFile
            .run(
                &serde_json::json!({ "path": "a.pdf", "pages": "1-2" }),
                &ctx_of(&ws),
            )
            .await
            .unwrap();
        assert!(out.contains("--- Page 1 ---"), "{out}");
        assert!(out.contains("--- Page 2 ---"), "{out}");
        assert!(!out.contains("--- Page 3 ---"), "{out}");
        assert!(out.contains("这次只解析了 2 页"), "{out}");
    }

    /// 整份读参与去重；带 pages 的读不参与（行号对应的是抽出来的那几页）。
    #[tokio::test]
    async fn whole_pdf_read_is_deduped_but_paged_read_is_not() {
        let tmp = TempDir::new("pdf-dedup");
        tmp.bytes("a.pdf", &make_test_pdf(&["Alpha", "Beta"]));
        let ws = Workspace::new(&tmp.0).unwrap();
        let state = crate::tools::read_state::ReadState::new();

        let args = serde_json::json!({ "path": "a.pdf" });
        let first = ReadFile
            .run(&args, &ctx_of(&ws).with_read_state(&state))
            .await
            .unwrap();
        assert!(first.contains("Alpha"), "{first}");

        let again = ReadFile
            .run(&args, &ctx_of(&ws).with_read_state(&state))
            .await
            .unwrap();
        assert!(again.contains("没有改过"), "{again}");

        let paged = ReadFile
            .run(
                &serde_json::json!({ "path": "a.pdf", "pages": "2" }),
                &ctx_of(&ws).with_read_state(&state),
            )
            .await
            .unwrap();
        assert!(paged.contains("--- Page 2 ---"), "{paged}");
        assert!(!paged.contains("没有改过"), "{paged}");
    }

    /// 扩展名像文档、魔数不对：类型化错误，绝不回落到「当文本念」。
    #[tokio::test]
    async fn document_extension_with_wrong_magic_is_a_typed_error() {
        let tmp = TempDir::new("pdf-bad-magic");
        tmp.file("bad.pdf", "not really a pdf");
        tmp.file("a.xlsx", "not really a workbook");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = ReadFile
            .run(&serde_json::json!({ "path": "bad.pdf" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("没有找到 PDF"), "{}", e.message());

        let e = ReadFile
            .run(&serde_json::json!({ "path": "a.xlsx" }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(e.message().contains("XLSX"), "{}", e.message());
    }
}
