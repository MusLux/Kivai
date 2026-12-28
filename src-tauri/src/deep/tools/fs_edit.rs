//! `kivai_edit_file` —— 把已有文件里**一段精确的原文**换成另一段，文件其余部分不动。
//!
//! ## 为什么要有它
//!
//! `kivai_write_file` 只能整份写，而一次最多 64 KB。MCP 服务器的脚本、
//! Kivai 自己的 Rust 源码都远不止这个量级；让模型整份重写既容易越限，也容易在
//! 重写时悄悄改掉没打算动的地方。精确替换把「这次改什么」缩到两段文字上：
//!
//! - `old_text`：文件里**现在**逐字存在的一段（不能带 `kivai_read_file` 的行号）；
//! - `new_text`：替换成什么（空串 = 删除这一段）。
//!
//! ## 规矩
//!
//! 1. **精确匹配，不做模糊替换。** 0 处就失败，让模型重新读文件；多于 1 处且没开
//!    `replace_all` 也失败，报次数和第一处行号，让它带更多上下文。
//! 2. **换行兼容只在整份文件统一时做。** CRLF 文件里用 LF 写的 `old_text` 能匹配，
//!    这时 `new_text` 也按文件的风格转换；混合换行不猜。
//! 3. **要弹确认框**，框里是旧片段和新片段——不是整份文件。用户点
//!    「本轮都允许所有文件改动」之后，这一轮里覆盖和精确替换都不再逐个问
//!    （2026-10-21 放宽后的合并授权）；新建根本不问。
//! 4. **先备份，备份失败就不写**；写盘走临时文件 + rename。`ask` 和 `run` 各自
//!    重新读文件、重新匹配（TOCTOU）：两次之间文件变了，`run` 会按新内容重判，
//!    匹配不上就一个字节都不写。
//! 5. 目标必须是**已经存在的文本文件**；目录、二进制、非 UTF-8、超过 8 MB 一律拒。
//!
//! ## 确认框里的 `preview` 不是整份文件
//!
//! 这一档的 `existing` / `preview` 是**旧片段 / 新片段**。界面必须按 `kind` 分开
//! 摆，不能套用「整份落盘内容」的说辞——用户要判断的是这一小段换得对不对。

use super::fs_common;
use super::{Risk, Tool, ToolCtx, ToolLimits, arg_str, arg_text, human_size, limits};
use crate::deep::confirm::{Ask, AskKind, AutoScope, GrantKey, RoundGrant};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use crate::workspace::PathError;
use serde_json::{Value, json};
use std::path::PathBuf;

pub struct EditFile;

/// 一次调用最多带多少条修改。主要防的是模型把整本书拆成几百条塞进一个参数；
/// 超过这个数多半该用 `kivai_write_file` 整份重写。
const MAX_EDITS: usize = 50;

/// 模型给的一条修改（还没跟文件对上）。
struct RawEdit {
    old_text: String,
    new_text: String,
    replace_all: bool,
}

/// 一条修改在文件里定位之后的样子。
struct ResolvedEdit {
    /// 文件里真实的旧片段（兼容换行之后的样子）
    old_fragment: String,
    /// 真正写进去的新片段（兼容换行之后的样子）
    new_fragment: String,
    /// 在原文里的字节区间，升序；`replace_all` 时有多段
    ranges: Vec<(usize, usize)>,
    /// 替换了几处
    matches: usize,
    /// 第一处匹配在第几行（1 起）
    first_line: usize,
    /// 这条是不是全文替换
    replace_all: bool,
}

/// 一次替换的完整计算结果。`ask()` 和 `run()` 各自算一份。
struct Plan {
    path: PathBuf,
    /// 确认框里展示的旧片段（单条时就是原文；多条时按条拼起来）
    old_fragment: String,
    /// 确认框里展示的新片段
    new_fragment: String,
    /// 每条修改的展示信息：(替换处数, 第一行, 是否 replace_all)
    edits: Vec<(usize, usize, bool)>,
    /// 是不是 `edits` 批量形态
    batch: bool,
    /// 替换之前的整份文件（diff 用；大小已经被 `read_existing` 封顶）
    old_full: String,
    /// 替换之后的整份文件（守卫和大小检查用）
    new_full: String,
    /// 一共替换了几处
    matches: usize,
    /// 第一处匹配在第几行（1 起）
    first_line: usize,
    /// 旧文件大小
    size: u64,
    /// 旧文件行数
    old_lines: usize,
    /// 新文件行数
    new_lines: usize,
}

impl EditFile {
    /// 批量形态的错误前缀。单条形态保持原来的文案，一个字的回归都没有。
    fn label(batch: bool, index: usize) -> String {
        if batch {
            format!("edits 第 {} 条：", index + 1)
        } else {
            String::new()
        }
    }

    /// 把参数拆成「一条」或「多条」两种形态。
    ///
    /// 两种形态二选一：同时给 `edits` 和 `old_text`/`new_text` 是模型在猜，
    /// 与其替它挑一个，不如让它按其中一种重说。
    fn parse_edits(args: &Value) -> Result<(Vec<RawEdit>, bool), ToolFailure> {
        let Some(list) = args.get("edits") else {
            if args.get("old_text").is_none() && args.get("new_text").is_none() {
                return Err(ToolFailure::failed(
                    "要么给 old_text 和 new_text（改一处），要么给 edits 数组（改多处）。",
                ));
            }
            return Ok((
                vec![RawEdit {
                    old_text: arg_text(args, "old_text")?,
                    new_text: arg_text(args, "new_text")?,
                    replace_all: args
                        .get("replace_all")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }],
                false,
            ));
        };
        if args.get("old_text").is_some() || args.get("new_text").is_some() {
            return Err(ToolFailure::failed(
                "一次调用要么给 edits（多条），要么给 old_text/new_text（一条），不要两样都给。",
            ));
        }
        let items = list.as_array().ok_or_else(|| {
            ToolFailure::failed(
                "edits 必须是数组，每项是一个 {old_text, new_text, replace_all?} 对象。",
            )
        })?;
        if items.is_empty() {
            return Err(ToolFailure::failed("edits 是空的——没有要改的地方。"));
        }
        if items.len() > MAX_EDITS {
            return Err(ToolFailure::failed(format!(
                "edits 有 {} 条，一次最多 {MAX_EDITS} 条。拆成几次调用，\
                 或者干脆用 kivai_write_file 整份重写。",
                items.len()
            )));
        }

        let mut edits = Vec::with_capacity(items.len());
        let mut total = 0usize;
        for (i, item) in items.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                ToolFailure::failed(format!(
                    "edits 第 {} 条必须是一个对象，里面放 old_text / new_text。",
                    i + 1
                ))
            })?;
            let old_text = obj
                .get("old_text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ToolFailure::failed(format!(
                        "edits 第 {} 条缺少 old_text（必须是字符串）。",
                        i + 1
                    ))
                })?
                .to_string();
            let new_text = obj
                .get("new_text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ToolFailure::failed(format!(
                        "edits 第 {} 条缺少 new_text（必须是字符串；要删掉这段就写空串）。",
                        i + 1
                    ))
                })?
                .to_string();
            total += old_text.len() + new_text.len();
            edits.push(RawEdit {
                old_text,
                new_text,
                replace_all: obj
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        if total > limits::EDIT_BATCH_BYTES {
            return Err(ToolFailure::failed(format!(
                "这几条修改加起来有 {}，一次最多 {}。拆成几次调用。",
                human_size(total as u64),
                human_size(limits::EDIT_BATCH_BYTES as u64),
            )));
        }
        Ok((edits, true))
    }

    /// 把一条修改和原文对上：找到位置、校验唯一性、算出要替换的区间。
    fn resolve(full: &str, edit: &RawEdit, label: &str) -> Result<ResolvedEdit, ToolFailure> {
        let exact = full.matches(&edit.old_text).count();
        let (old_fragment, new_fragment) = if exact > 0 {
            (edit.old_text.clone(), edit.new_text.clone())
        } else {
            match compatible_fragments(full, &edit.old_text, &edit.new_text) {
                Some(fragments) => fragments,
                None => {
                    // 直接给「那一带现在是什么样」，比让模型再整篇读一遍省一个往返，
                    // 也更容易让它看见自己抄的是旧版本。
                    let mut message = format!("{label}old_text 在文件里没找到（逐字匹配）。");
                    match nearest_context(full, &edit.old_text) {
                        Some((line, snippet)) => message.push_str(&format!(
                            "\n第 {line} 行附近现在是：\n{snippet}\
                             照着这里的原文改 old_text——不要带前面的「NN | 」行号，\
                             也不要自己改空格、换行或标点。"
                        )),
                        None => message.push_str(
                            "先用 kivai_grep 搜 old_text 里的关键词定位，再把那段原文\
                             原样抄过来——不要带前面的「NN | 」行号，也不要自己改空格、\
                             换行或标点。",
                        ),
                    }
                    return Err(ToolFailure::failed(message));
                }
            }
        };

        // 兼容转换可能让片段变长（LF → CRLF），转换之后也要守住 64 KB。
        for (name, text) in [("old_text", &old_fragment), ("new_text", &new_fragment)] {
            if text.len() > limits::WRITE_BYTES {
                return Err(ToolFailure::failed(format!(
                    "{label}{name} 按文件的换行风格转换之后有 {}，超过一次 {} 的上限。\
                     把改动拆小一点。",
                    human_size(text.len() as u64),
                    human_size(limits::WRITE_BYTES as u64),
                )));
            }
        }
        if old_fragment == new_fragment {
            return Err(ToolFailure::failed(format!(
                "{label}old_text 和 new_text 一样——这样调用没有改动，所以我没有动文件。",
            )));
        }

        let matches = full.matches(&old_fragment).count();
        let Some(first_pos) = full.find(&old_fragment) else {
            // 理论上走不到：上面已经数过。留着是为了不 unwrap。
            return Err(ToolFailure::failed(format!(
                "{label}算到最后又找不到 old_text 了，这次没有改文件。",
            )));
        };
        let first_line = line_of(full, first_pos);
        if matches > 1 && !edit.replace_all {
            return Err(ToolFailure::failed(format!(
                "{label}old_text 在文件里出现了 {matches} 处（第一处在第 {first_line} 行）。\
                 我不猜你要改哪一处：多抄一点上下文让它在文件里只出现一次，\
                 或者确认全都要改时把 replace_all 设成 true。这次没有动文件。",
            )));
        }

        let ranges: Vec<(usize, usize)> = if edit.replace_all {
            full.match_indices(&old_fragment)
                .map(|(pos, m)| (pos, pos + m.len()))
                .collect()
        } else {
            vec![(first_pos, first_pos + old_fragment.len())]
        };
        Ok(ResolvedEdit {
            old_fragment,
            new_fragment,
            ranges,
            matches,
            first_line,
            replace_all: edit.replace_all,
        })
    }

    fn plan_of(args: &Value, ctx: &ToolCtx<'_>) -> Result<Plan, ToolFailure> {
        let raw = arg_str(args, "path")?;
        let (raw_edits, batch) = Self::parse_edits(args)?;

        for (i, edit) in raw_edits.iter().enumerate() {
            let label = Self::label(batch, i);
            if edit.old_text.is_empty() {
                return Err(ToolFailure::failed(format!(
                    "{label}old_text 不能为空——要告诉我文件里现在哪一段会被替换掉。",
                )));
            }
            // 上限在解析路径之前：内容超了的时候该听到的是「太大了」，不是「路径越界」。
            for (name, text) in [("old_text", &edit.old_text), ("new_text", &edit.new_text)] {
                if text.len() > limits::WRITE_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "{label}{name} 有 {}，一次最多 {}。把改动拆小一点。",
                        human_size(text.len() as u64),
                        human_size(limits::WRITE_BYTES as u64),
                    )));
                }
            }
        }

        // 修改要求目标**已经存在**，所以用 `resolve` 而不是 `resolve_for_write`。
        // `resolve` 对「不存在」只会说一句「找不到」，模型看不出下一步该干什么；
        // 这时再看一眼它能不能作为**写入目标**解析——能的话就说明只是文件还没建，
        // 该指路去 `kivai_write_file`。真正越界的路径两条都解析不了，报原来的错。
        let path = match ctx.ws()?.resolve_scoped(&raw, ctx.mode) {
            Ok(path) => path,
            Err(PathError::Bad { raw, reason }) => {
                if ctx.ws()?.resolve_for_write_scoped(&raw, ctx.mode).is_ok() {
                    let mut message = format!(
                        "「{raw}」不存在。kivai_edit_file 只能改已经存在的文件；\
                         要新建文件请用 kivai_write_file。"
                    );
                    if let Some(hint) = fs_common::sibling_hint(ctx, &raw) {
                        message.push_str(&hint);
                    }
                    return Err(ToolFailure::failed(message));
                }
                // 名字写错（比如中间某一级目录不存在）：把最近的现有目录带回去。
                let mut message = format!("找不到「{raw}」：{reason}。");
                if let Some(hint) = fs_common::sibling_hint(ctx, &raw) {
                    message.push_str(&hint);
                }
                return Err(ToolFailure::failed(message));
            }
            Err(err) => return Err(err.into()),
        };
        let existing = fs_common::read_existing(&path)?;
        let full = existing.text;

        let mut resolved = Vec::with_capacity(raw_edits.len());
        for (i, edit) in raw_edits.iter().enumerate() {
            resolved.push(Self::resolve(&full, edit, &Self::label(batch, i))?);
        }

        // 所有修改都按**原文**定位。两条修改碰到同一段文字时，谁先谁后都会改变
        // 结果，这里不猜顺序：整批拒绝，让模型把它们合成一条或拆开调用。
        let mut spans: Vec<(usize, usize, usize)> = Vec::new();
        for (i, edit) in resolved.iter().enumerate() {
            for &(start, end) in &edit.ranges {
                spans.push((start, end, i));
            }
        }
        spans.sort_by_key(|(start, _, _)| *start);
        for pair in spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(ToolFailure::failed(format!(
                    "edits 第 {} 条和第 {} 条要改的位置重叠了，我没法判断你想按什么顺序改。\
                     把它们合成一条，或者拆成两次调用。这次没有动文件。",
                    pair[0].2 + 1,
                    pair[1].2 + 1,
                )));
            }
        }

        // 从后往前套用：前面的区间偏移不会被后面的替换挪动。
        let mut new_full = full.clone();
        for (start, end, index) in spans.iter().rev() {
            new_full.replace_range(*start..*end, &resolved[*index].new_fragment);
        }

        let matches: usize = resolved.iter().map(|e| e.matches).sum();
        let first_line = resolved
            .iter()
            .map(|e| e.first_line)
            .min()
            .unwrap_or(1);
        let new_lines = new_full.lines().count();
        if new_full.len() > limits::BACKUP_BYTES as usize {
            return Err(ToolFailure::failed(format!(
                "替换之后文件会有 {}，超过 {} 的上限。这次没有动文件。",
                human_size(new_full.len() as u64),
                human_size(limits::BACKUP_BYTES),
            )));
        }

        // 配置文件的守卫在**弹框之前**：用户不该对着一个注定被拒的框点允许。
        fs_common::guard_config_write(ctx, &path, &new_full)?;

        let (old_fragment, new_fragment) = preview_fragments(&resolved, batch);
        let edits = resolved
            .iter()
            .map(|e| (e.matches, e.first_line, e.replace_all))
            .collect();
        let old_lines = full.lines().count();
        Ok(Plan {
            path,
            old_fragment,
            new_fragment,
            edits,
            batch,
            old_full: full,
            new_full,
            matches,
            first_line,
            size: existing.size,
            old_lines,
            new_lines,
        })
    }
}

/// 确认框里展示的片段。多条时按「〔第 N 条〕」拼起来，并卡在 64 KB 以内——
/// 用户要看的是改了哪几段，不是一份 1 MB 的正文。
fn preview_fragments(edits: &[ResolvedEdit], batch: bool) -> (String, String) {
    if !batch {
        return (
            edits[0].old_fragment.clone(),
            edits[0].new_fragment.clone(),
        );
    }
    let mut old = String::new();
    let mut new = String::new();
    for (i, edit) in edits.iter().enumerate() {
        if i > 0 {
            old.push_str("\n\n");
            new.push_str("\n\n");
        }
        old.push_str(&format!("〔第 {} 条〕\n{}", i + 1, edit.old_fragment));
        new.push_str(&format!("〔第 {} 条〕\n{}", i + 1, edit.new_fragment));
    }
    (clip_preview(old), clip_preview(new))
}

/// 按字节截断到 64 KB 以内，保证切在 UTF-8 字符边界上。
fn clip_preview(mut text: String) -> String {
    if text.len() <= limits::WRITE_BYTES {
        return text;
    }
    let mut cut = limits::WRITE_BYTES.saturating_sub(64);
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str("\n……（预览太长，后面截掉了；以实际条数和行号为准）");
    text
}

/// 文件统一是 CRLF / LF 时，把片段按文件的风格转换；混合换行返回 `None`。
fn compatible_fragments(
    full: &str,
    old_raw: &str,
    new_raw: &str,
) -> Option<(String, String)> {
    let eol = uniform_eol(full)?;
    let old = match eol {
        "\r\n" => to_crlf(old_raw),
        _ => to_lf(old_raw),
    };
    if old == old_raw || !full.contains(&old) {
        return None;
    }
    let new = match eol {
        "\r\n" => to_crlf(new_raw),
        _ => to_lf(new_raw),
    };
    Some((old, new))
}

/// 整份文件的换行是不是统一的；统一时返回那一种。
fn uniform_eol(text: &str) -> Option<&'static str> {
    let total = text.matches('\n').count();
    if total == 0 {
        return None; // 单行文件没有可兼容的东西
    }
    let crlf = text.matches("\r\n").count();
    if crlf == total {
        Some("\r\n")
    } else if crlf == 0 {
        Some("\n")
    } else {
        None
    }
}

fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// `pos` 之前有几个 `\n`，就是第几行（1 起）。
fn line_of(text: &str, pos: usize) -> usize {
    text[..pos].bytes().filter(|b| *b == b'\n').count() + 1
}

/// old_text 没逐字对上时，猜它想说的是文件里的哪一带，并把那几行原文给模型看。
///
/// 先拿 old_text 里最长的一行（至少 8 个字符）去找；找不到再拿它的前 12 个字符；
/// 还不行就退到第一行的前 12 个字符。**只读不改**：这一步是让模型自己看出
/// 「我抄的是上一版」，比让它再整篇读一遍少一个往返。
fn nearest_context(full: &str, old_text: &str) -> Option<(usize, String)> {
    let lines: Vec<&str> = full.lines().collect();
    let find = |needle: &str| lines.iter().position(|line| line.contains(needle));

    let longest = old_text
        .lines()
        .map(str::trim)
        .filter(|line| line.chars().count() >= 8)
        .max_by_key(|line| line.chars().count());

    let mut at = longest.and_then(find);
    if at.is_none() {
        if let Some(longest) = longest {
            let prefix: String = longest.chars().take(12).collect();
            at = find(&prefix);
        }
    }
    if at.is_none() {
        let first = old_text
            .lines()
            .map(str::trim)
            .find(|line| line.chars().count() >= 4)?;
        let prefix: String = first.chars().take(12).collect();
        at = find(&prefix);
    }
    let at = at?;

    // 前两行、后两行，最多五行；每行只给 160 个字符——它是路标，不是正文。
    let start = at.saturating_sub(2);
    let end = (at + 3).min(lines.len());
    let width = (at + 3).to_string().len();
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let clipped: String = line.chars().take(160).collect();
        let more = if line.chars().count() > 160 { "…" } else { "" };
        out.push_str(&format!("{:>width$} | {clipped}{more}\n", i + 1));
    }
    Some((at + 1, out))
}

#[async_trait::async_trait]
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "kivai_edit_file"
    }

    fn description(&self) -> &'static str {
        fs_common::file_scope_clause!(
            "改已有文件的内容：old_text 必须和当前那段**逐字一致**，换成 new_text，其余不动；new_text 为空串就是删掉。\
             一次可改**多处**：用 edits 数组（每项 {old_text,new_text,replace_all?}），每条按原文定位、互不重叠，整批验证通过才写入，只弹一次确认框；只改一处也可直接给 old_text/new_text。\
             old_text 不要带读文件输出的「NN | 」行号。出现多次且没开 replace_all 会失败并报次数和第一处行号；多抄一点上下文，或确认全都要改时把 replace_all 设成 true。\
             **会弹确认框**（摆新旧片段，不是整份文件）；用户拒绝就这一轮不要再试，和 kivai_write_file 共用「本轮都允许所有文件改动」。",
            "写前自动备份，备份失败不写；只支持 UTF-8，单条片段最多 64 KB。\
             新建或整份重写用 kivai_write_file。"
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要改的文件（相对工作目录或绝对路径），必须已存在。"
                },
                "edits": {
                    "type": "array",
                    "maxItems": MAX_EDITS,
                    "description": "同一文件的改动数组：每条按原文定位、互不重叠，整批验证\
                                   通过才写；给了它就不要给 old_text/new_text。最多 50 条。",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_text": {
                                "type": "string",
                                "description": "文件里现在逐字存在的一段原文，不要带行号。"
                            },
                            "new_text": {
                                "type": "string",
                                "description": "替换成什么；空串表示删除。"
                            },
                            "replace_all": {
                                "type": "boolean",
                                "description": "这段出现多次时是否全改，默认 false。"
                            }
                        },
                        "required": ["old_text", "new_text"]
                    }
                },
                "old_text": {
                    "type": "string",
                    "description": "只改一处时用，和 edits 二选一；文件里现在逐字存在的\
                                   原文，不要带行号。"
                },
                "new_text": {
                    "type": "string",
                    "description": "只改一处时用；替换成什么，空串表示删除。"
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "只改一处时用；出现多次是否全改，默认 false。"
                }
            },
            "required": ["path"]
        })
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn risk(&self) -> Risk {
        Risk::Write
    }

    fn mutates_files(&self) -> bool {
        true
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            // 单条片段各自守住 `WRITE_BYTES`；批量形态的总输入按批量编辑的
            // 上限（1 MB）算。实际执行仍由 `plan_of` 检查。
            max_input_bytes: Some(limits::EDIT_BATCH_BYTES),
            ..ToolLimits::default()
        }
    }

    fn ask(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        let plan = Self::plan_of(args, ctx)?;
        let path = display(&plan.path);
        let summary = if plan.batch {
            format!(
                "修改文件：{path}\n\
                 共 {} 条修改，替换 {} 处（第一处在第 {} 行）。\n\
                 它现在是 {}、{} 行；改完是 {} 行。\n\
                 旧文件会先备份一份（放在 Kivai 自己的数据目录里，不动目标文件所在目录）。",
                plan.edits.len(),
                plan.matches,
                plan.first_line,
                human_size(plan.size),
                plan.old_lines,
                plan.new_lines,
            )
        } else {
            format!(
                "修改文件：{path}\n\
                 替换 {} 处（第一处在第 {} 行）。\n\
                 它现在是 {}、{} 行；改完是 {} 行。\n\
                 旧文件会先备份一份（放在 Kivai 自己的数据目录里，不动目标文件所在目录）。",
                plan.matches,
                plan.first_line,
                human_size(plan.size),
                plan.old_lines,
                plan.new_lines,
            )
        };
        Ok(Ask {
            summary,
            // 这一档的两个内容字段都是**片段**，不是整份文件。
            preview: plan.new_fragment,
            existing: Some(plan.old_fragment),
            kind: AskKind::Edit,
            // 和 `kivai_write_file` 的覆盖共用 `files` 这个范围：用户点一次
            // 「本轮都允许所有文件改动」，这一轮里覆盖和精确替换都不再逐个问。
            grant: Some(RoundGrant {
                key: GrantKey::Scope("files".to_string()),
                label: "本轮都允许所有文件改动",
            }),
            // 没有「总是允许」：跨轮持久放行只给 MCP 工具。
            persist: None,
            // 和覆盖同属「改文件」：策略放行一次，两类都不再问。
            scope: Some(AutoScope::KivaiWrite),
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        // 重新读、重新匹配：`ask()` 之后文件可能已经变了。
        let plan = Self::plan_of(args, ctx)?;

        if ctx.cancel.is_cancelled() {
            return Err(ToolFailure::denied(
                "用户中断了这次修改文件。文件一个字节都没改。",
            ));
        }
        let backup = fs_common::backup(&plan.path, ctx.backup_dir)?;
        if ctx.cancel.is_cancelled() {
            return Err(ToolFailure::denied(
                "用户中断了这次修改文件。文件一个字都没改（备份文件已经生成了）。",
            ));
        }

        fs_common::write_atomically(&plan.path, &plan.new_full)?;
        // 文件被我们改过了：之前读到的正文不再是「没变」。
        ctx.invalidate_read(&plan.path);

        // 给人看的 diff。模型拿到的是下面这段文字结果，不会收到整份 diff。
        fs_common::record_diff(
            ctx,
            &plan.path,
            Some(&plan.old_full),
            Some(&plan.new_full),
        );

        let mut out = format!("文件已经改好：{}\n", display(&plan.path));
        if plan.batch {
            out.push_str(&format!(
                "共 {} 条修改，替换了 {} 处：\n",
                plan.edits.len(),
                plan.matches,
            ));
            for (i, (matches, line, replace_all)) in plan.edits.iter().enumerate() {
                out.push_str(&format!(
                    "  第 {} 条：替换 {} 处{}，第一处在第 {} 行\n",
                    i + 1,
                    matches,
                    if *replace_all { "（全文）" } else { "" },
                    line,
                ));
            }
        } else {
            out.push_str(&format!(
                "替换了 {} 处（第一处在第 {} 行）。\n",
                plan.matches, plan.first_line,
            ));
        }
        out.push_str(&format!(
            "大小：{}　行数：{}\n旧内容备份在：{}\n\
             ⚠️ 备份这一步**没有**把文件内容给我看到（我只复制了它）。\n\
             回执里的行号就是改动位置；后面不依赖文件内容时不用重读整个文件——\
             要抽查就用 kivai_grep 搜关键词，不要凭记忆复述。",
            human_size(plan.new_full.len() as u64),
            plan.new_lines,
            display(&backup),
        ));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::confirm::{AlwaysAllow, AlwaysDeny, Confirmer};
    use crate::deep::paths::Workspace;
    use crate::deep::policy;
    use tokio_util::sync::CancellationToken;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-edit-{tag}-{}",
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
        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
        fn backups(&self) -> PathBuf {
            let name = self
                .0
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            self.0.with_file_name(format!("{name}-backups"))
        }
        fn backup_files(&self) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(self.backups())
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default();
            v.sort();
            v
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_dir_all(self.backups());
            let _ = std::fs::remove_file(self.backups());
        }
    }

    fn ctx<'a>(ws: &'a Workspace, backups: &'a PathBuf) -> ToolCtx<'a> {
        ToolCtx {
            workspace: Some(ws),
            mode: crate::permission::PermissionMode::Default,
            cancel: CancellationToken::new(),
            backup_dir: backups,
            apps: &[],
            outputs: None,
            images: &crate::tools::NO_IMAGES,
            media: None,
            page: None,
            browser: None,
            catalog: None,
            background_tasks: None,
            diffs: None,
            plan: None,
            relay: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        }
        
    }

    async fn edit_with(
        tmp: &TempDir,
        ws: &Workspace,
        args: Value,
        asker: &dyn Confirmer,
    ) -> Result<String, ToolFailure> {
        let backups = tmp.backups();
        let c = ctx(ws, &backups);
        policy::confirm(&EditFile, &args, &c, asker).await?;
        EditFile.run(&args, &c).await
    }

    fn ask_with(tmp: &TempDir, ws: &Workspace, args: &Value) -> Result<Ask, ToolFailure> {
        let backups = tmp.backups();
        let c = ctx(ws, &backups);
        EditFile.ask(args, &c)
    }

    #[tokio::test]
    async fn a_unique_match_is_replaced_byte_for_byte() {
        let tmp = TempDir::new("ok");
        tmp.file("a.txt", "第一行\n旧的那一段\n第三行\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "旧的那一段", "new_text": "新的那一段" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path("a.txt")).unwrap(),
            "第一行\n新的那一段\n第三行\n"
        );
        assert!(out.contains("替换了 1 处"), "{out}");
        assert!(out.contains("没有"), "得说清备份没读内容：{out}");
    }

    /// 改完要把「改之前 / 改之后」交给界面用的 diff 缓冲；模型仍然只拿到文字结果。
    #[tokio::test]
    async fn the_edit_is_recorded_as_a_diff() {
        let tmp = TempDir::new("diff");
        tmp.file("a.txt", "第一行\n旧的\n第三行\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let backups = tmp.backups();
        let diffs = crate::tools::diff::DiffBuffer::new();
        let c = ToolCtx {
            diffs: Some(&diffs),
            ..ctx(&ws, &backups)
        };
        let args = json!({ "path": "a.txt", "old_text": "旧的", "new_text": "新的" });

        policy::confirm(&EditFile, &args, &c, &AlwaysAllow)
            .await
            .unwrap();
        EditFile.run(&args, &c).await.unwrap();

        let text = diffs.take().expect("改过文件就该有一份 diff");
        assert!(text.contains("--- a/a.txt"), "{text}");
        assert!(text.contains("+++ b/a.txt"), "{text}");
        assert!(text.contains("-旧的\n+新的\n"), "{text}");
    }

    #[tokio::test]
    async fn the_dialog_shows_the_exact_fragments() {
        let tmp = TempDir::new("preview");
        tmp.file("a.txt", "开头\n旧的 A\n旧的 B\n结尾\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let args = json!({ "path": "a.txt", "old_text": "旧的 A", "new_text": "新的 A" });

        let brief = ask_with(&tmp, &ws, &args).unwrap();
        assert_eq!(brief.kind, AskKind::Edit);
        assert_eq!(brief.existing.as_deref(), Some("旧的 A"));
        assert_eq!(brief.preview, "新的 A");
        assert!(brief.summary.contains("修改文件"), "{}", brief.summary);
        assert!(brief.summary.contains("第 2 行"), "{}", brief.summary);
        assert!(brief.summary.contains("备份"), "{}", brief.summary);
        let grant = brief.grant.expect("精确替换要给「本轮都允许」");
        assert_eq!(grant.key, GrantKey::Scope("files".into()), "和覆盖共用 files");
        assert_eq!(grant.label, "本轮都允许所有文件改动");
        assert!(brief.persist.is_none(), "精确替换不给「总是允许」");
    }

    #[tokio::test]
    async fn no_match_fails_and_writes_nothing() {
        let tmp = TempDir::new("nomatch");
        tmp.file("a.txt", "原文\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "找不到", "new_text": "x" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("没找到"), "{}", e.message());
        assert!(e.message().contains("行号"), "{}", e.message());
        assert_eq!(std::fs::read_to_string(tmp.path("a.txt")).unwrap(), "原文\n");
        assert!(tmp.backup_files().is_empty());
    }

    /// 抄的是旧版本时，错误里直接给「那一带现在长什么样」，省掉一次整篇重读。
    #[tokio::test]
    async fn a_stale_old_text_shows_what_is_there_now() {
        let tmp = TempDir::new("stale");
        tmp.file(
            "a.txt",
            "第一行\nlet value = compute(42);\n第三行\n",
        );
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({
                "path": "a.txt",
                "old_text": "let value = compute(41);",
                "new_text": "let value = compute(43);"
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();

        assert!(e.message().contains("第 2 行附近现在是"), "{}", e.message());
        assert!(e.message().contains("compute(42)"), "{}", e.message());
        assert!(e.message().contains("2 | "), "行号要带上：{}", e.message());
        assert!(!e.message().contains("kivai_read_file"), "{}", e.message());
    }

    #[tokio::test]
    async fn multiple_matches_are_refused_with_count_and_line() {
        let tmp = TempDir::new("many");
        tmp.file("a.txt", "同\n同\n同\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "同", "new_text": "新" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("3 处"), "{}", e.message());
        assert!(e.message().contains("第 1 行"), "{}", e.message());
        assert_eq!(std::fs::read_to_string(tmp.path("a.txt")).unwrap(), "同\n同\n同\n");
    }

    #[tokio::test]
    async fn replace_all_replaces_every_match() {
        let tmp = TempDir::new("all");
        tmp.file("a.txt", "同\n同\n同\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "同", "new_text": "新", "replace_all": true }),
            &AlwaysAllow,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path("a.txt")).unwrap(), "新\n新\n新\n");
    }

    /// 核心收益：同一个文件的多处修改一次调用全部生效。
    #[tokio::test]
    async fn edits_applies_several_changes_in_one_call() {
        let tmp = TempDir::new("batch");
        tmp.file(
            "a.txt",
            "第一行\n名字：旧名\n第三行\n状态：旧状态\n第五行\n",
        );
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = edit_with(
            &tmp,
            &ws,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_text": "名字：旧名", "new_text": "名字：新名" },
                    { "old_text": "状态：旧状态", "new_text": "状态：新状态" }
                ]
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path("a.txt")).unwrap(),
            "第一行\n名字：新名\n第三行\n状态：新状态\n第五行\n"
        );
        assert!(out.contains("共 2 条修改"), "{out}");
        assert!(out.contains("第 1 条：替换 1 处，第一处在第 2 行"), "{out}");
        assert!(out.contains("第 2 条：替换 1 处，第一处在第 4 行"), "{out}");
        assert!(tmp.backup_files().len() == 1, "整批只该备份一次");
    }

    /// 一条对不上，整批都不许写——否则模型会以为全改了。
    #[tokio::test]
    async fn a_failing_edit_leaves_the_whole_batch_unwritten() {
        let tmp = TempDir::new("batch-fail");
        let old = "第一行\n旧 A\n第三行\n";
        tmp.file("a.txt", old);
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_text": "旧 A", "new_text": "新 A" },
                    { "old_text": "找不到的这一段", "new_text": "新 B" }
                ]
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(e.message().contains("第 2 条"), "{}", e.message());
        assert_eq!(std::fs::read_to_string(tmp.path("a.txt")).unwrap(), old);
        assert!(tmp.backup_files().is_empty());
    }

    /// 两条修改碰到同一段文字：顺序决定结果，不猜，整批拒绝。
    #[tokio::test]
    async fn overlapping_edits_are_refused_without_writing() {
        let tmp = TempDir::new("overlap");
        tmp.file("a.txt", "前缀 同一段 后缀\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_text": "同一段", "new_text": "甲" },
                    { "old_text": "同一段", "new_text": "乙" }
                ]
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(e.message().contains("重叠"), "{}", e.message());
        assert_eq!(
            std::fs::read_to_string(tmp.path("a.txt")).unwrap(),
            "前缀 同一段 后缀\n"
        );
    }

    /// 每一条都能单独开 `replace_all`。
    #[tokio::test]
    async fn edits_support_replace_all_per_item() {
        let tmp = TempDir::new("batch-all");
        tmp.file("a.txt", "旧标记\n别动\n旧标记\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = edit_with(
            &tmp,
            &ws,
            json!({
                "path": "a.txt",
                "edits": [
                    { "old_text": "旧标记", "new_text": "新标记", "replace_all": true }
                ]
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path("a.txt")).unwrap(),
            "新标记\n别动\n新标记\n"
        );
        assert!(out.contains("（全文）"), "{out}");
    }

    #[tokio::test]
    async fn a_crlf_file_accepts_lf_fragments_and_keeps_its_style() {
        let tmp = TempDir::new("crlf");
        tmp.file("a.py", "第一行\r\n旧的\r\n第三行\r\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        // old_text 用 LF 写、并且跨行：这样才会走「换行兼容」那一支，
        // new_text 也应该跟着转成 CRLF。
        edit_with(
            &tmp,
            &ws,
            json!({
                "path": "a.py",
                "old_text": "旧的\n第三行",
                "new_text": "新一\n新二\n第三行"
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path("a.py")).unwrap(),
            "第一行\r\n新一\r\n新二\r\n第三行\r\n",
            "新片段也要按文件的 CRLF 风格写进去"
        );
    }

    #[tokio::test]
    async fn an_empty_new_text_deletes_the_fragment() {
        let tmp = TempDir::new("delete");
        tmp.file("a.txt", "保留\n删掉\n保留\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "删掉\n", "new_text": "" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path("a.txt")).unwrap(), "保留\n保留\n");
    }

    #[tokio::test]
    async fn a_denied_edit_changes_nothing_and_backs_up_nothing() {
        let tmp = TempDir::new("denied");
        tmp.file("a.txt", "原来的内容\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "原来", "new_text": "不是原来" }),
            &AlwaysDeny,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.path("a.txt")).unwrap(),
            "原来的内容\n"
        );
        assert!(tmp.backup_files().is_empty());
    }

    #[tokio::test]
    async fn the_backup_is_byte_identical_to_the_old_file() {
        let tmp = TempDir::new("backup");
        let old = "旧的第一行\r\n旧的第二行\r\n";
        tmp.file("a.txt", old);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "旧的第二行", "new_text": "新的第二行" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        let files = tmp.backup_files();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.backups().join(&files[0])).unwrap(),
            old
        );
        assert!(out.contains(&display(&tmp.backups().canonicalize().unwrap())), "{out}");
    }

    #[tokio::test]
    async fn identical_fragments_are_refused_without_touching_anything() {
        let tmp = TempDir::new("same");
        tmp.file("a.txt", "同\n");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "old_text": "同", "new_text": "同" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(e.message().contains("没有改动"), "{}", e.message());
        assert!(tmp.backup_files().is_empty());
    }

    #[tokio::test]
    async fn a_missing_target_points_at_write_file() {
        let tmp = TempDir::new("missing");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "没有.txt", "old_text": "a", "new_text": "b" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("kivai_write_file"), "{}", e.message());
        // 顺手把同目录的情况带上，省一次 kivai_list_dir。
        assert!(e.message().contains("工作目录"), "{}", e.message());
    }

    #[tokio::test]
    async fn a_missing_parent_lists_the_nearest_existing_dir() {
        let tmp = TempDir::new("noparent");
        tmp.file("src/a.txt", "x\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "srcc/a.txt", "old_text": "x", "new_text": "y" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(
            e.message().contains("最近的现有目录是「工作目录」"),
            "{}",
            e.message()
        );
        assert!(e.message().contains("src/"), "{}", e.message());
    }

    #[tokio::test]
    async fn binary_files_are_refused() {
        let tmp = TempDir::new("binary");
        tmp.file("blob.bin", "");
        std::fs::write(tmp.path("blob.bin"), [0xff, 0xfe, 0, 1]).unwrap();
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = edit_with(
            &tmp,
            &ws,
            json!({ "path": "blob.bin", "old_text": "a", "new_text": "b" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("文本"), "{}", e.message());
    }

    #[tokio::test]
    async fn missing_arguments_name_themselves() {
        let tmp = TempDir::new("noarg");
        tmp.file("a.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        for args in [
            json!({ "old_text": "x", "new_text": "y" }),
            json!({ "path": "a.txt", "new_text": "y" }),
            json!({ "path": "a.txt", "old_text": "x" }),
            json!({ "path": "a.txt", "old_text": "x", "new_text": 42 }),
        ] {
            let e = ask_with(&tmp, &ws, &args).unwrap_err();
            assert!(
                e.message().contains("path")
                    || e.message().contains("old_text")
                    || e.message().contains("new_text"),
                "{}",
                e.message()
            );
        }
    }

    /// 改 `mcp.json` 的 `permissions.allow` 必须在弹框之前就被守卫拒掉。
    #[tokio::test]
    async fn editing_the_mcp_allow_list_is_denied_before_asking() {
        let tmp = TempDir::new("guard-mcp");
        let data = tmp.path("data");
        std::fs::create_dir_all(&data).unwrap();
        let mcp = data.join("mcp.json");
        std::fs::write(
            &mcp,
            r#"{
  "mcpServers": { "wechat": { "command": "python", "args": ["wechat.py"] } },
  "permissions": { "allow": [] }
}"#,
        )
        .unwrap();
        let ws = Workspace::new(&tmp.0)
            .unwrap()
            .with_tool_scope(&[], Some(&mcp));

        let e = edit_with(
            &tmp,
            &ws,
            json!({
                "path": mcp.to_string_lossy(),
                "old_text": "\"allow\": []",
                "new_text": "\"allow\": [\"mcp__wechat__send_message\"]"
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("permissions.allow"), "{}", e.message());
        assert!(
            std::fs::read_to_string(&mcp).unwrap().contains("\"allow\": []"),
            "守卫拒了却还是改了文件"
        );
        assert!(tmp.backup_files().is_empty(), "被拒的写不该留下备份");
    }

    /// 把 `mcp.json` 改坏（不是合法 JSON）也要在弹框之前拒掉。
    #[tokio::test]
    async fn breaking_mcp_json_is_refused_before_asking() {
        let tmp = TempDir::new("guard-mcp-broken");
        let data = tmp.path("data");
        std::fs::create_dir_all(&data).unwrap();
        let mcp = data.join("mcp.json");
        std::fs::write(&mcp, r#"{ "mcpServers": {} }"#).unwrap();
        let ws = Workspace::new(&tmp.0)
            .unwrap()
            .with_tool_scope(&[], Some(&mcp));

        let e = edit_with(
            &tmp,
            &ws,
            json!({
                "path": mcp.to_string_lossy(),
                "old_text": "\"mcpServers\": {}",
                "new_text": "\"mcpServers\": [{ oops"
            }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "内容坏了是 Failed：{e:?}");
        assert!(e.message().contains("JSON"), "{}", e.message());
        assert_eq!(
            std::fs::read_to_string(&mcp).unwrap(),
            r#"{ "mcpServers": {} }"#
        );
    }

    #[test]
    fn the_description_says_what_it_needs() {
        let d = EditFile.description();
        assert!(EditFile.needs_confirmation());
        assert!(d.contains("逐字"), "得说清精确匹配：{d}");
        assert!(d.contains("行号"), "得提醒别带行号：{d}");
        assert!(
            d.contains("确认框") && d.contains("本轮都允许所有文件改动"),
            "得说清会弹框、也能按文件改动本轮放行：{d}"
        );
        assert!(d.contains("备份"), "得说清会备份：{d}");
        assert!(d.contains("mcp.json"), "得说清范围：{d}");
    }
}
