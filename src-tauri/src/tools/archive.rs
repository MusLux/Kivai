//! `kivai_tool_result`：按句柄取回一条归档的工具结果原文。
//!
//! ## 为什么要单独一个工具
//!
//! 复杂任务里，模型前几轮读过文件、跑过命令、抓过网页；到了第五轮，上下文里
//! 只剩「调过 `kivai_read_file`、参数是…、成功、摘要…」这些元数据。这些元数据
//! 足够让它知道**该不该再读一次**，但不够让它回答「刚才那个函数到底怎么写的」。
//! 没有取回入口，它只能整份重读——既慢，又可能读到已经变了的文件。
//!
//! 不复用 `kivai_read_file`：那个读的是用户的工作目录文件，受工作目录白名单、
//! 路径规范化、编码/二进制判断那一整套约束。归档原文在 Kivai 数据目录自己的
//! `tool-results/<session_id>/` 下，按句柄取，只接受白名单句柄；把两者混成一个
//! 工具，等于给「按任意路径读文件」开了个后门。
//!
//! ## 边界
//!
//! - 只能取**本会话**的归档。句柄里带会话内的行 id，但查询仍然按 `session_id`
//!   过滤；换会话、删会话都取不到。
//! - 基础路径（深度AI 关着）只能取 Web/Media 的归档；本机工具的结果一条不露。
//! - 只读，不需要确认：它读的是 Kivai 自己的库，不碰用户文件、不跑程序。
//! - 取不到时返回一句正常说明，不报「数据库错误」——句柄过期/被清理是常态。

use crate::domain::{ToolOutcome, ToolSource};
use crate::error::Result;
use crate::permission::PermissionMode;
use crate::tool_replay::ArchivedResult;
use crate::tools::{Tool, ToolCtx, ToolFailure};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// 取归档原文的入口。实现放在 `state`（那里才有连接和会话 id），工具只认这个
/// trait，测试里换成假的就行。
pub trait ArchiveAccess: Send + Sync {
    /// 按句柄取一段，`offset`/`limit` 按**字符**算。取不到返回 `Ok(None)`。
    fn read(
        &self,
        archive_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<ArchivedResult>>;
}

/// 单个原始结果文件最多保留 64 MiB（前缀）。超出的尾部直接截掉并在
/// `tool_result_files.truncated` 标记——只截存储上限，不做中间省略。
pub const TOOL_RESULT_FILE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// 单个会话的原始结果文件总量上限；超过按最旧优先清理原始文件。
pub const TOOL_RESULT_SESSION_MAX_BYTES: i64 = 128 * 1024 * 1024;

/// 所有会话的原始结果文件总量上限。
pub const TOOL_RESULT_GLOBAL_MAX_BYTES: i64 = 512 * 1024 * 1024;

/// 原始结果文件保留天数（按文件/数据库行创建时间算）。
pub const TOOL_RESULT_RETENTION_DAYS: i64 = 30;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// 孤儿文件（数据库里已经没有对应行）的宽限期：防止把正在写入、还没来得及
/// 登记的文件误删。核对/删除失败留下的文件也会在宽限期后的启动清扫里重试。
const ORPHAN_GRACE_MS: i64 = DAY_MS;
/// 原子写临时文件的宽限期。
const TEMP_GRACE_MS: i64 = 60 * 60 * 1000;

/// 原始结果文件相对数据目录的路径。`archive_id` 只由字母、数字、下划线组成，
/// `session_id` 也来自 Kivai 自己生成的 id；写入前仍会做一次字符白名单校验。
pub fn tool_result_rel_path(session_id: &str, archive_id: &str) -> Option<String> {
    fn safe(s: &str) -> bool {
        !s.is_empty()
            && s.len() <= 160
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }
    (safe(session_id) && safe(archive_id))
        .then(|| format!("tool-results/{session_id}/{archive_id}.txt"))
}

/// 把路径解析到数据目录下，不信任库里的相对路径。
pub fn resolve_result_path(data_dir: &std::path::Path, rel_path: &str) -> Option<std::path::PathBuf> {
    if rel_path.is_empty()
        || rel_path.contains("..")
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains(':')
    {
        return None;
    }
    Some(data_dir.join(rel_path))
}

/// 写入原始结果文件（原子替换）。只保留前 64 MiB 的完整前缀，按 UTF-8
/// 字符边界截断；返回 `(相对路径, 实际写入字节, 原文总字节, 是否因 64MiB 截断)`。
pub fn write_result_file(
    data_dir: &std::path::Path,
    session_id: &str,
    archive_id: &str,
    body: &str,
) -> Result<(String, i64, i64, bool)> {
    let rel = tool_result_rel_path(session_id, archive_id)
        .ok_or_else(|| crate::error::KivaiError::Msg("归档句柄包含非法字符。".into()))?;
    let original_bytes = body.len();
    let end = if original_bytes <= TOOL_RESULT_FILE_MAX_BYTES {
        original_bytes
    } else {
        let mut end = TOOL_RESULT_FILE_MAX_BYTES;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        end
    };
    let truncated = end < original_bytes;
    let path = data_dir.join(&rel);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp, &body.as_bytes()[..end])?;
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok((rel, end as i64, original_bytes as i64, truncated))
}

/// 界面展开单步时最多读多少字节的原始结果文件。
pub const UI_OUTPUT_MAX_BYTES: usize = 256 * 1024;

/// 读取原始结果文件的前 `max_bytes` 字节（界面展开单步用）。
/// 返回 `(文本, 是否因为超过 max_bytes 截断)`；文件不存在返回 `Ok(None)`。
pub fn read_result_file_prefix(
    data_dir: &std::path::Path,
    rel_path: &str,
    max_bytes: usize,
) -> Result<Option<(String, bool)>> {
    use std::io::Read;
    let Some(path) = resolve_result_path(data_dir, rel_path) else {
        return Ok(None);
    };
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let file_len = match file.metadata() {
        Ok(m) => m.len() as usize,
        Err(_) => max_bytes.saturating_add(1),
    };
    let read_len = max_bytes.min(file_len);
    let mut buf = vec![0u8; read_len];
    let mut filled = 0;
    while filled < read_len {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    let text = match std::str::from_utf8(&buf) {
        Ok(s) => s.to_string(),
        Err(e) => {
            if e.error_len().is_none() {
                // 截断落在多字节字符中间：丢掉不完整的尾巴。
                String::from_utf8_lossy(&buf[..e.valid_up_to()]).into_owned()
            } else {
                String::from_utf8_lossy(&buf).into_owned()
            }
        }
    };
    let truncated = file_len > filled;
    Ok(Some((text, truncated)))
}

/// 读取原始结果文件并按字符分页。文件不存在/读不出来返回 `Ok(None)`。
pub fn read_result_file(
    data_dir: &std::path::Path,
    rel_path: &str,
    offset: usize,
    limit: usize,
) -> Result<Option<(String, usize)>> {
    let Some(path) = resolve_result_path(data_dir, rel_path) else {
        return Ok(None);
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let text = String::from_utf8_lossy(&bytes);
    let total = text.chars().count();
    let page: String = text.chars().skip(offset).take(limit).collect();
    Ok(Some((page, total)))
}

/// 删除一个会话的工具结果目录（清空消息/删会话/删项目用）。目录不存在不算错。
pub fn remove_session_results(data_dir: &std::path::Path, session_id: &str) -> Result<()> {
    let safe = !session_id.is_empty()
        && session_id.len() <= 160
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !safe {
        return Ok(());
    }
    let dir = data_dir.join("tool-results").join(session_id);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// 删除数据库已经宣告作废的若干原始文件（按相对路径）。失败只影响磁盘回收，
/// 启动清扫会继续接住留下孤儿文件。
pub fn remove_result_files(data_dir: &std::path::Path, rel_paths: &[String]) {
    for rel in rel_paths {
        if let Some(path) = resolve_result_path(data_dir, rel) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("[归档] 原始结果文件没删掉（{}）：{e}", path.display()),
            }
            if let Some(parent) = path.parent() {
                // 目录里还有别的会话结果时会失败，这是正常的。
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

/// 启动时清扫磁盘上的工具结果文件：
/// - 超过保留期的文件（含仍被索引引用的）直接删；
/// - 数据库索引里没有的孤儿文件过宽限期再删；
/// - 原子写留下的临时文件过更短的宽限期删；
/// - 顺手收掉空目录。失败的文件留到下次启动再扫。
///
/// `live` 是数据库里当前有效（`evicted_at IS NULL` 且文件存在）的相对路径集合。
pub fn sweep_result_files(
    data_dir: &std::path::Path,
    live: &std::collections::HashSet<String>,
    now_ms: i64,
) -> Result<usize> {
    let root = data_dir.join("tool-results");
    let sessions = match std::fs::read_dir(&root) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut removed = 0;
    let retention_cutoff = now_ms - TOOL_RESULT_RETENTION_DAYS * DAY_MS;
    for session in sessions.flatten() {
        let dir_path = session.path();
        let Ok(meta) = session.metadata() else { continue };
        if !meta.is_dir() {
            continue;
        }
        let dir_name = session.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(&dir_path) else { continue };
        for file in files.flatten() {
            let path = file.path();
            let Ok(fmeta) = file.metadata() else { continue };
            if !fmeta.is_file() {
                continue;
            }
            let name = file.file_name().to_string_lossy().into_owned();
            let mtime_ms = fmeta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(now_ms);
            let age = now_ms.saturating_sub(mtime_ms);
            let rel = format!("tool-results/{dir_name}/{name}");
            // 非 `.txt` 都是原子写留下的临时文件（`<id>.tmp-<pid>-<nanos>`）。
            let remove = if !name.ends_with(".txt") {
                age > TEMP_GRACE_MS
            } else if mtime_ms < retention_cutoff {
                true
            } else if !live.contains(&rel) {
                age > ORPHAN_GRACE_MS
            } else {
                false
            };
            if remove {
                match std::fs::remove_file(&path) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => eprintln!("[归档] 启动清扫没删掉（{}）：{e}", path.display()),
                }
            }
        }
        // 目录空了就收掉；还有文件时 remove_dir 会失败，正常。
        if std::fs::read_dir(&dir_path)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(&dir_path);
        }
    }
    // 根目录空了也收掉（下次写入会重新建）。
    if std::fs::read_dir(&root)
        .map(|mut it| it.next().is_none())
        .unwrap_or(false)
    {
        let _ = std::fs::remove_dir(&root);
    }
    Ok(removed)
}

pub const NAME: &str = "kivai_tool_result";

/// 单次默认、最多取回多少字符。默认够一次普通文件读取；上限和上下文里
/// 最新一轮的结果上限一致，再大就该分几次取。
const DEFAULT_LIMIT: usize = 8_000;
const MAX_LIMIT: usize = 20_000;

pub struct ReadToolResult {
    access: Arc<dyn ArchiveAccess>,
    /// 这个工具落进轨迹时算哪一层。基础路径给 `Web`，深度路径给 `Deep`。
    source: ToolSource,
}

impl ReadToolResult {
    pub fn new(access: Arc<dyn ArchiveAccess>, source: ToolSource) -> Self {
        Self { access, source }
    }
}

#[async_trait]
impl Tool for ReadToolResult {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "取回之前某次工具调用的完整结果。回放里被截断的结果附有「可取回 …」提示；\
         细节不够时把那个 id 原样传进来。只取本会话的归档；offset/limit 按字符算，\
         一次最多 20000。"
    }

    /// 读的是 Kivai 自己的数据库，不是用户的工作目录；不要工作目录、不要确认。
    fn is_local(&self) -> bool {
        false
    }

    fn required_mode(&self) -> PermissionMode {
        PermissionMode::ReadOnly
    }

    fn source(&self) -> ToolSource {
        self.source
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "归档句柄：「取回：kivai_tool_result(id=\"…\")」引号里那串，逐字抄。"
                },
                "offset": {
                    "type": "integer",
                    "description": "从第几个字符开始取，默认 0；接着上次读完的位置继续用。",
                    "minimum": 0
                },
                "limit": {
                    "type": "integer",
                    "description": "最多取多少字符；默认 8000，最大 20000。",
                    "minimum": 1,
                    "maximum": MAX_LIMIT
                }
            },
            "required": ["id"]
        })
    }

    async fn run(&self, args: &Value, _ctx: &ToolCtx<'_>) -> std::result::Result<String, ToolFailure> {
        self.fetch(args).await
    }
}

impl ReadToolResult {
    /// `run` 去掉用不到的 `ToolCtx` 之后的那部分，测试直接调它。
    async fn fetch(&self, args: &Value) -> std::result::Result<String, ToolFailure> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolFailure::failed("缺少 id 参数：要取哪一条归档。"))?
            .to_string();

        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(0);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);

        let found = self
            .access
            .read(&id, offset, limit)
            .map_err(|e| ToolFailure::failed(format!("取回归档失败：{e}")))?;
        let Some(found) = found else {
            return Ok(format!(
                "找不到归档 {id}。它可能属于别的会话、在较早对话整理时被清理，\
                 或本来就没有归档原文；需要内容就重新调用原来的工具。"
            ));
        };

        Ok(render(&id, offset, limit, &found))
    }
}

fn render(id: &str, offset: usize, limit: usize, found: &ArchivedResult) -> String {
    if found.evicted {
        return format!(
            "[归档原文] id={id}｜工具 {}｜原始输出已清理

             这条结果的原始输出文件已按容量或保留期清理，无法再取回原文；             需要内容就重新调用原来的工具。",
            found.tool
        );
    }
    // 被拒绝的归档不再吐原文：原文里的拒绝理由只属于当时那次调用的权限档，
    // 取回时照原样给模型，等于让它拿旧档位推断现在能不能做。只留中性事实。
    if found.outcome == Some(ToolOutcome::Denied) {
        return format!(
            "[归档原文] id={id}｜工具 {}｜当时被拒绝\n\n{}",
            found.tool,
            crate::tool_replay::DENIED_HISTORY_RESULT
        );
    }
    let outcome = match found.outcome {
        Some(ToolOutcome::Ok) => "成功",
        Some(ToolOutcome::Failed) => "失败",
        Some(ToolOutcome::Denied) => "被拒绝",
        None => "未知",
    };
    let start = offset.min(found.total_chars);
    let end = (start + limit).min(found.total_chars);
    // 原文被头尾截断过时，两个数不一样：占位里说的是原文大小，能翻页的只有
    // 归档保留的这一段。两个都摆出来，模型才不会以为「还有几十万字没取」。
    let size = if found.original_chars > found.total_chars {
        format!(
            "原文 {} 字（归档保留 {} 字）",
            found.original_chars, found.total_chars
        )
    } else {
        format!("原文 {} 字", found.total_chars)
    };
    let page = if start >= found.total_chars {
        format!("第 {start} 字之后（已到末尾）")
    } else {
        format!("本次第 {start}–{end} 字")
    };
    let mut out = format!(
        "[归档原文] id={id}｜工具 {}｜{outcome}｜{size}｜{page}\n\n",
        found.tool
    );
    if start >= found.total_chars {
        out.push_str(&format!(
            "offset={offset} 已经到归档末尾（共 {} 字），没有更多内容。",
            found.total_chars
        ));
        return out;
    }
    out.push_str(&found.text);
    if end < found.total_chars {
        out.push_str(&format!(
            "\n\n…还有 {} 字。继续读：kivai_tool_result(id=\"{id}\", offset={end}, limit={})",
            found.total_chars - end,
            limit.min(MAX_LIMIT),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeAccess {
        result: Option<ArchivedResult>,
        seen: std::sync::Mutex<Vec<(String, usize, usize)>>,
    }

    impl FakeAccess {
        fn new(result: Option<ArchivedResult>) -> Self {
            Self {
                result,
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl ArchiveAccess for FakeAccess {
        fn read(
            &self,
            archive_id: &str,
            offset: usize,
            limit: usize,
        ) -> Result<Option<ArchivedResult>> {
            self.seen
                .lock()
                .unwrap()
                .push((archive_id.to_string(), offset, limit));
            Ok(self.result.as_ref().map(|r| ArchivedResult {
                tool: r.tool.clone(),
                outcome: r.outcome,
                original_chars: r.original_chars,
                total_chars: r.total_chars,
                text: r.text.chars().skip(offset).take(limit).collect(),
                evicted: r.evicted,
            }))
        }
    }

    #[test]
    fn render_puts_metadata_on_the_first_line() {
        let found = ArchivedResult {
            tool: "kivai_read_file".into(),
            outcome: Some(ToolOutcome::Ok),
            original_chars: 100,
            total_chars: 100,
            text: "文件内容".into(),
            evicted: false,
        };
        let out = render("ar_x_0_0", 0, 200, &found);
        let first = out.lines().next().unwrap();
        assert!(first.starts_with("[归档原文]"));
        assert!(first.contains("kivai_read_file"));
        assert!(first.contains("原文 100 字"));
        assert!(out.contains("文件内容"));
        assert!(!out.contains("继续读"));
    }

    #[test]
    fn render_tells_the_model_how_to_continue() {
        let found = ArchivedResult {
            tool: "kivai_run_command".into(),
            outcome: Some(ToolOutcome::Failed),
            original_chars: 5_000,
            total_chars: 5_000,
            text: "x".repeat(1_000),
            evicted: false,
        };
        let out = render("ar_y_0_0", 0, 1_000, &found);
        assert!(out.contains("失败"));
        assert!(out.contains("还有 4000 字"));
        assert!(out.contains("offset=1000"));
    }

    #[test]
    fn render_distinguishes_original_size_from_archived_size() {
        let found = ArchivedResult {
            tool: "kivai_read_file".into(),
            outcome: Some(ToolOutcome::Ok),
            original_chars: 500_000,
            total_chars: 200_000,
            text: "x".into(),
            evicted: false,
        };
        let out = render("ar_big_0_0", 0, 8_000, &found);
        let first = out.lines().next().unwrap();
        assert!(first.contains("原文 500000 字（归档保留 200000 字）"));
    }

    /// 被拒绝的归档不能把当时的拒绝理由再交给模型——权限只认本轮。
    #[test]
    fn denied_archive_hides_the_old_reason() {
        let found = ArchivedResult {
            tool: "kivai_read_file".into(),
            outcome: Some(ToolOutcome::Denied),
            original_chars: 50,
            total_chars: 50,
            text: "「C:/secret」在允许的范围之外".into(),
            evicted: false,
        };
        let out = render("ar_deny_0_0", 0, 8_000, &found);
        assert!(out.contains("当时被拒绝"));
        assert!(!out.contains("允许的范围之外"), "{out}");
        assert!(out.contains("当前权限"));
    }

    #[test]
    fn render_explains_when_offset_is_past_the_end() {
        let found = ArchivedResult {
            tool: "kivai_read_file".into(),
            outcome: Some(ToolOutcome::Ok),
            original_chars: 100,
            total_chars: 100,
            text: String::new(),
            evicted: false,
        };
        let out = render("ar_end_0_0", 500, 8_000, &found);
        assert!(out.contains("已经到归档末尾（共 100 字）"));
        assert!(out.contains("没有更多内容"));
    }

    #[tokio::test]
    async fn missing_archive_is_a_normal_answer() {
        let tool = ReadToolResult::new(Arc::new(FakeAccess::new(None)), ToolSource::Deep);
        let out = tool
            .fetch(&serde_json::json!({ "id": "ar_missing_0_0" }))
            .await
            .unwrap();
        assert!(out.contains("找不到归档"));
        assert!(out.contains("重新调用原来的工具"));
    }

    #[test]
    fn limit_is_clamped_and_offset_defaults_to_zero() {
        let access = Arc::new(FakeAccess::new(Some(ArchivedResult {
            tool: "t".into(),
            outcome: None,
            original_chars: 50_000,
            total_chars: 50_000,
            text: String::new(),
            evicted: false,
        })));
        let tool = ReadToolResult::new(access.clone(), ToolSource::Deep);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tool.fetch(&serde_json::json!({ "id": "ar_z_0_0", "limit": 999_999 }))
                .await
                .unwrap();
        });
        let seen = access.seen.lock().unwrap();
        assert_eq!(seen[0], ("ar_z_0_0".to_string(), 0, MAX_LIMIT));
    }

    #[tokio::test]
    async fn missing_id_is_a_failure() {
        let tool = ReadToolResult::new(
            Arc::new(FakeAccess::new(None)),
            ToolSource::Deep,
        );
        let err = tool
            .fetch(&serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolFailure::Failed(_)));
    }

    /// 取结果的 schema 每轮都付；压短后用预算钉住。
    #[test]
    fn the_schema_stays_within_budget() {
        let tool = ReadToolResult::new(Arc::new(FakeAccess::new(None)), ToolSource::Deep);
        let spec = tool.spec();
        let desc = spec.description.chars().count();
        assert!(desc <= 100, "说明长到 {desc} 字：{}", spec.description);
        let params = serde_json::to_string(&spec.parameters).unwrap();
        let chars = params.chars().count();
        assert!(chars <= 325, "参数 schema 长到 {chars} 字：{params}");
    }

    /// 句柄逐字抄、按字符分页、单次上限——这三条不能压没。
    #[test]
    fn the_description_keeps_the_paging_contract() {
        let d = ReadToolResult::new(Arc::new(FakeAccess::new(None)), ToolSource::Deep)
            .description()
            .to_string();
        for word in ["原样传进来", "字符", "20000", "本会话"] {
            assert!(d.contains(word), "说明丢了「{word}」：{d}");
        }
    }

    struct TempData(std::path::PathBuf);

    impl TempData {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-archive-test-{tag}-{}",
                crate::db::new_id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempData {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_result_file_round_trips_and_overwrites_atomically() {
        let dir = TempData::new("write");
        let root = dir.path();
        let (rel, raw, original, truncated) =
            write_result_file(root, "sess_1", "ar_row_0_0", "第一份").unwrap();
        assert_eq!(rel, "tool-results/sess_1/ar_row_0_0.txt");
        assert_eq!((raw, original, truncated), (9, 9, false));
        assert_eq!(
            std::fs::metadata(root.join(&rel)).unwrap().len(),
            9
        );

        let (page, total) = read_result_file(root, &rel, 1, 1).unwrap().unwrap();
        assert_eq!((page.as_str(), total), ("一", 3));
        let (prefix, cut) = read_result_file_prefix(root, &rel, 4).unwrap().unwrap();
        assert_eq!(prefix, "第", "多字节字符被切掉尾巴，只留完整前缀");
        assert!(cut);
        let (full, cut) = read_result_file_prefix(root, &rel, 1024).unwrap().unwrap();
        assert_eq!((full.as_str(), cut), ("第一份", false));

        let (rel2, raw, _, truncated) =
            write_result_file(root, "sess_1", "ar_row_0_0", "覆盖后的内容").unwrap();
        assert_eq!(rel2, rel);
        assert_eq!((raw, truncated), (18, false));
        let (full, _) = read_result_file_prefix(root, &rel, 1024).unwrap().unwrap();
        assert_eq!(full, "覆盖后的内容");
        // 不留下临时文件。
        let names: Vec<String> = std::fs::read_dir(root.join("tool-results/sess_1"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["ar_row_0_0.txt".to_string()]);

        assert!(write_result_file(root, "../bad", "ar_1", "x").is_err());
        assert!(read_result_file_prefix(root, "../escape.txt", 10).unwrap().is_none());
    }

    #[test]
    fn write_result_file_keeps_only_the_64mib_prefix() {
        let dir = TempData::new("truncate");
        let root = dir.path();
        let body = "a".repeat(TOOL_RESULT_FILE_MAX_BYTES + 7);
        let (rel, raw, original, truncated) =
            write_result_file(root, "sess", "ar_big_0_0", &body).unwrap();
        assert_eq!(raw, TOOL_RESULT_FILE_MAX_BYTES as i64);
        assert_eq!(original, (TOOL_RESULT_FILE_MAX_BYTES + 7) as i64);
        assert!(truncated);
        assert_eq!(
            std::fs::metadata(root.join(&rel)).unwrap().len(),
            TOOL_RESULT_FILE_MAX_BYTES as u64
        );
        let (text, cut) =
            read_result_file_prefix(root, &rel, TOOL_RESULT_FILE_MAX_BYTES).unwrap().unwrap();
        assert_eq!(text.len(), TOOL_RESULT_FILE_MAX_BYTES);
        assert!(!cut, "文件本身就只存了前缀");
    }

    fn set_age(path: &std::path::Path, age_ms: i64) {
        let t = std::time::SystemTime::now()
            - std::time::Duration::from_millis(age_ms.max(0) as u64);
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn sweep_result_files_enforces_retention_orphan_and_temp_grace() {
        let dir = TempData::new("sweep");
        let root = dir.path();
        let now = crate::db::now_ms();
        let day = DAY_MS;
        let s1 = root.join("tool-results/s1");
        let s2 = root.join("tool-results/s2");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::create_dir_all(&s2).unwrap();
        let touch = |path: &std::path::Path, age_ms: i64| {
            std::fs::write(path, b"x").unwrap();
            set_age(path, age_ms);
        };
        // 仍被索引引用、但超过保留期：删。
        touch(&s1.join("live-old.txt"), 31 * day);
        // 仍被索引引用、还在保留期内：留。
        touch(&s1.join("live.txt"), 0);
        // 孤儿文件：宽限期内留，过期删。
        touch(&s1.join("orphan-new.txt"), 60 * 60 * 1000);
        touch(&s1.join("orphan-old.txt"), 2 * day);
        // 原子写临时文件：宽限期内留，过期删。
        touch(&s1.join("x.tmp-1-2"), 10 * 60 * 1000);
        touch(&s1.join("y.tmp-1-2"), 2 * 60 * 60 * 1000);
        // 目录里只有过期孤儿：删完顺手删空目录。
        touch(&s2.join("gone.txt"), 2 * day);

        let live: std::collections::HashSet<String> = [
            "tool-results/s1/live-old.txt".to_string(),
            "tool-results/s1/live.txt".to_string(),
        ]
        .into_iter()
        .collect();
        let removed = sweep_result_files(root, &live, now).unwrap();
        assert_eq!(removed, 4);
        assert!(!s1.join("live-old.txt").exists());
        assert!(s1.join("live.txt").exists());
        assert!(s1.join("orphan-new.txt").exists());
        assert!(!s1.join("orphan-old.txt").exists());
        assert!(s1.join("x.tmp-1-2").exists());
        assert!(!s1.join("y.tmp-1-2").exists());
        assert!(!s2.exists(), "空会话目录要收掉");
        assert!(root.join("tool-results").exists());

        let empty_root = TempData::new("sweep-empty");
        std::fs::create_dir_all(empty_root.path().join("tool-results/s")).unwrap();
        assert_eq!(
            sweep_result_files(empty_root.path(), &Default::default(), now).unwrap(),
            0
        );
        assert!(
            !empty_root.path().join("tool-results").exists(),
            "根目录空了也收掉"
        );
        // 目录根本不存在不算错。
        assert_eq!(
            sweep_result_files(
                &empty_root.path().join("nope"),
                &Default::default(),
                now
            )
            .unwrap(),
            0
        );
    }
}
