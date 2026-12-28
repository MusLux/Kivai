//! 写文件工具共用的那几件事：读旧文本、备份、原子写、写配置前的守卫。
//!
//! `fs_write` 和 `fs_edit` 都会动用户已有的文件，两条路对「看不见的东西不谈确认」
//! 和「备份失败就不写」必须是同一套判据。各写一份的话，迟早会有一边漏掉
//! `(os error …)`、忘了检查 NUL，或者备份失败还继续写——而那几件事在界面上
//! 看不出来。

use super::{ToolCtx, ToolFailure, human_size, limits};
use crate::deep::paths::{describe_io, display};
use crate::deep::mcp;
use crate::permission::PermissionMode;
use crate::workspace::{PathError, Workspace};
use std::path::{Path, PathBuf};

/// 写 / 改 / 补丁三个工具共用的「允许范围」句子：只在这里写一次。
///
/// 判据本来就只有一份（`Workspace::resolve_for_write`），文案也收成一份，
/// 免得三条说明各漂各的。展开成 `concat!`，`description()` 仍是 `&'static str`；
/// 参数只接调用点的字面量，`concat!` 不负责展开别的宏。
macro_rules! file_scope_clause {
    ($before:literal, $after:literal $(,)?) => {
        concat!(
            $before,
            "范围：默认权限是工作目录、全局扩展目录、MCP 工具源码目录和 mcp.json 本身，\
             其它地方会被拒；完全权限任意位置。",
            $after,
        )
    };
}
pub(crate) use file_scope_clause;

/// 一个**已经存在、看得懂**的文本文件。
pub(crate) struct ExistingText {
    /// 完整正文（UTF-8、不含 NUL）
    pub text: String,
    /// 磁盘上的字节数（不是 `text.len()`：两者对 UTF-8 文本是同一个数，但用
    /// metadata 更接近用户看到的大小）
    pub size: u64,
}

/// 读一个已有的文本文件，并过那三道「看不见就不许动」的检查。
///
/// 目录和不存在也在这里报：`fs_write` 在调用之前会先判（不存在 = 新建），
/// `fs_edit` 则必须让目标已经存在，两条路都能直接拿这里的错误给人看。
pub(crate) fn read_existing(path: &Path) -> Result<ExistingText, ToolFailure> {
    if path.is_dir() {
        return Err(ToolFailure::failed(format!(
            "「{}」是一个目录，不是文件。要看它里面有什么请用 kivai_list_dir。",
            display(path)
        )));
    }
    if !path.exists() {
        return Err(ToolFailure::failed(format!(
            "「{}」不存在。要新建文件请用 kivai_write_file。",
            display(path)
        )));
    }

    let meta = std::fs::metadata(path).map_err(|e| {
        ToolFailure::failed(format!("看 {} 时出错：{}", display(path), describe_io(&e)))
    })?;

    // ① 大小。理由见 `limits::BACKUP_BYTES`（备份要几秒 + 这个体量多半不是文本）
    if meta.len() > limits::BACKUP_BYTES {
        return Err(ToolFailure::denied(format!(
            "「{}」有 {}，太大了，我不会动它。这一版能改的只有 {} 以内的文本文件——\
             这么大的多半不是一份文件的正文（日志、数据库、镜像都长这样），\
             改它出的错你和我都看不出来。要改的话，请用户自己动手。",
            display(path),
            human_size(meta.len()),
            human_size(limits::BACKUP_BYTES),
        )));
    }

    // ② 读出来（大小已经封顶，所以这一步不会吃掉一大块内存）
    let bytes = std::fs::read(path).map_err(|e| {
        ToolFailure::failed(format!("读 {} 时出错：{}", display(path), describe_io(&e)))
    })?;

    // ③ 是不是看得懂的文本。UTF-8 解不开 = 二进制；再补一个 NUL 检查：
    //    有些二进制（UTF-16 的、带填充的）能碰巧解码成功，而正文里带 `\0`
    //    的文件一定是二进制。
    let text = match std::str::from_utf8(&bytes) {
        Ok(t) if !t.contains('\0') => t.to_owned(),
        _ => {
            // 写/改只处理 UTF-8：按原编码写回，一旦有字符转不回去就会毁文件。
            // 但「是二进制」这个说法对 GBK/Big5/Shift_JIS 文件是错的，会让人
            // 以为文件坏了——认出来就照实说，并给出这边能走的路。
            let decoded = crate::text_encoding::decode(&bytes);
            if !decoded.lossy {
                if let Some(enc) = decoded.encoding {
                    return Err(ToolFailure::denied(format!(
                        "「{}」是 {enc} 编码的文本，不是 UTF-8。写/改只处理 UTF-8 文件\
                         ——按原编码写回，一旦有字符转不回去就会毁文件。要改请先另存成 \
                         UTF-8；只读请用 kivai_read_file（GBK/Big5/Shift_JIS 都能读）。",
                        display(path)
                    )));
                }
            }
            return Err(ToolFailure::denied(format!(
                "「{}」不是文本文件（里面有二进制内容），我不会动它：\
                 我在确认框里没法让你看清它现在是什么样，\
                 而看不见的东西谈不上确认。要读它请用 kivai_read_file\
                 （文本、PDF、PPTX、DOCX 都能读）。",
                display(path)
            )));
        }
    };

    Ok(ExistingText {
        size: meta.len(),
        text,
    })
}

/// 读类工具解析路径的统一入口。
///
/// 和直接 `resolve_scoped` 的唯一区别：目标不存在（`PathError::Bad`）时，把
/// 同一目录（或最近的现有上级目录）里有什么一并带回去。模型下一轮就不用再单独
/// 调一次 `kivai_list_dir`，也不会拿着相近的名字反复猜。
///
/// 越界（`Outside`）、只读目录、扩展未开启这些**不追加目录内容**：它们不是
/// 「名字写错了」，而是「这里不许看」，列出来等于把边界内的信息漏给边界外的路。
pub(crate) fn resolve_for_read(ctx: &ToolCtx<'_>, raw: &str) -> Result<PathBuf, ToolFailure> {
    resolve_for_read_in(ctx.ws()?, ctx.mode, raw)
}

/// [`resolve_for_read`] 的 workspace 版本：补丁工具手里已经是 `&Workspace`。
pub(crate) fn resolve_for_read_in(
    ws: &Workspace,
    mode: PermissionMode,
    raw: &str,
) -> Result<PathBuf, ToolFailure> {
    match ws.resolve_scoped(raw, mode) {
        Ok(path) => Ok(path),
        Err(PathError::Bad { raw, reason }) => {
            let mut message = format!("找不到「{raw}」：{reason}。");
            if let Some(hint) = sibling_hint_in(ws, mode, &raw) {
                message.push_str(&hint);
            }
            Err(ToolFailure::failed(message))
        }
        Err(err) => Err(err.into()),
    }
}

/// 文件不存在时，同一目录（或最近的现有上级目录）里有什么。
pub(crate) fn sibling_hint(ctx: &ToolCtx<'_>, raw: &str) -> Option<String> {
    sibling_hint_in(ctx.ws().ok()?, ctx.mode, raw)
}

pub(crate) fn sibling_hint_in(
    ws: &Workspace,
    mode: PermissionMode,
    raw: &str,
) -> Option<String> {
    let path = Path::new(raw);
    let missing = path.file_name()?.to_string_lossy().to_string();
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };

    let (label, dir, same) = nearest_existing_dir(ws, mode, &parent)?;
    Some(describe_dir(&dir, &label, same, Some(&missing)))
}

/// 写文件时上级目录不存在：列出最近的现有目录，别让模型原地猜下一层名字。
pub(crate) fn dir_hint(ctx: &ToolCtx<'_>, raw_dir: &str) -> Option<String> {
    let ws = ctx.ws().ok()?;
    let (label, dir, same) = nearest_existing_dir(ws, ctx.mode, Path::new(raw_dir))?;
    (!same).then(|| describe_dir(&dir, &label, same, None))
}

/// 从 `raw_dir` 往上找第一个存在的目录。
///
/// 返回（显示用的路径、真实路径、是否就是 `raw_dir` 本身）。最多退三层：再往上
/// 基本已经不是「这一层名字写错」，而是整条路径都不对；继续退只会列出工作目录
/// 根，对定位没帮助。
fn nearest_existing_dir(
    ws: &Workspace,
    mode: PermissionMode,
    raw_dir: &Path,
) -> Option<(String, PathBuf, bool)> {
    let mut current = if raw_dir.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        raw_dir.to_path_buf()
    };

    for depth in 0..4 {
        let (resolve_as, label) = if current.as_os_str() == "." {
            (".".to_string(), "工作目录".to_string())
        } else {
            let text = current.to_string_lossy().into_owned();
            (text.clone(), text)
        };
        if let Ok(dir) = ws.resolve_scoped(&resolve_as, mode) {
            if dir.is_dir() {
                return Some((label, dir, depth == 0));
            }
        }

        let parent = current.parent().map(Path::to_path_buf);
        match parent {
            Some(p) if p != current => {
                current = if p.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    p
                };
            }
            _ => break,
        }
    }
    None
}

/// 目录内容的一行提示。`same` 决定说「同一目录下」还是「最近的现有目录」。
///
/// 只列 20 项：这一步是为了让模型认出「名字写错了」，不是替 `kivai_list_dir`
/// 把整个目录搬过来。
fn describe_dir(dir: &Path, label: &str, same: bool, missing: Option<&str>) -> String {
    let mut entries: Vec<(String, bool)> = Vec::new();
    if let Ok(iter) = std::fs::read_dir(dir) {
        for entry in iter.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            entries.push((entry.file_name().to_string_lossy().to_string(), is_dir));
        }
    }
    entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let total = entries.len();

    let mut out = String::new();
    if let Some(missing) = missing {
        let folded = missing.to_lowercase();
        if let Some((name, _)) = entries
            .iter()
            .find(|(name, _)| name.to_lowercase() == folded && name != missing)
        {
            out.push_str(&format!("\n目录里有一个「{name}」，只差大小写，是不是它？"));
        }
    }

    if entries.is_empty() {
        out.push_str(&format!("\n「{label}」是空的。"));
        return out;
    }

    let shown: Vec<String> = entries
        .iter()
        .take(20)
        .map(|(name, is_dir)| {
            if *is_dir {
                format!("{name}/")
            } else {
                name.clone()
            }
        })
        .collect();
    let head = if same {
        format!("同一目录下有：{}", shown.join("、"))
    } else {
        format!("最近的现有目录是「{label}」，里面有：{}", shown.join("、"))
    };
    out.push_str(&format!(
        "\n{head}（共 {total} 项；用 kivai_list_dir 看全部）。"
    ));
    out
}

/// 动文件之前把旧文件整个抄一份到 Kivai 的备份目录，返回备份文件的**绝对路径**。
///
/// **失败就拒绝这次写**（不是「警告一下继续」）：备份是覆盖/修改这件事唯一的退路，
/// 退路没了就不该往前冲。
pub(crate) fn backup(path: &Path, dir: &Path) -> Result<PathBuf, ToolFailure> {
    // 备份目录是 Kivai 自己的（`%APPDATA%\com.kivai\app\backups\`），第一次用到
    // 才建。建不出来也算备份失败——那说明磁盘/权限有问题，不是「这次没备份也一样」。
    std::fs::create_dir_all(dir).map_err(|e| {
        ToolFailure::failed(format!(
            "建备份目录 {} 时出错：{}。没有备份我不敢动 {}。",
            display(dir),
            describe_io(&e),
            display(path)
        ))
    })?;

    let dest = dir.join(backup_name(path, dir));
    std::fs::copy(path, &dest).map_err(|e| {
        ToolFailure::failed(format!(
            "备份 {} 时出错：{}。没有备份我不敢动它。",
            display(path),
            describe_io(&e)
        ))
    })?;

    // 给出去的是**绝对路径**：模型接下来要在回答里提它，用户要能在资源管理器里
    // 把它粘进去。`canonicalize` 失败不报错：备份已经成了，拿到一个长一点的路径
    // 总比为了「路径更漂亮」把一次成功的备份说成失败强。
    Ok(std::fs::canonicalize(&dest).unwrap_or(dest))
}

/// 备份文件叫什么名字。
///
/// `{时间}-{原来的文件名}`：时间在前，备份目录按名字排序就是按时间排序
/// （「我改之前那一份」一眼能找到）；原来的文件名在后，扩展名留着，
/// 双击还能用对的程序打开。
///
/// 同一秒里对同一个文件的第二次备份会撞名（同一轮里连着改两次同一个文件是可能的），
/// 所以撞上了就补一个短后缀——`copy` 是会覆盖的，而**覆盖掉一份备份**等于这次备份
/// 白做了，那正是这个函数要防的。
fn backup_name(path: &Path, dir: &Path) -> String {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "文件".to_string());
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let plain = format!("{stamp}-{name}");
    if !dir.join(&plain).exists() {
        return plain;
    }
    let short: String = crate::db::new_id().chars().take(8).collect();
    format!("{stamp}-{short}-{name}")
}

/// 把一次文件改动交给界面用的 diff 缓冲。
///
/// 路径标签在这里统一算（相对工作目录、`/` 分隔），工具不再各写一份。没有缓冲
/// （测试、直接调工具的实现）时什么也不做——落盘不受影响，只是界面上没有那一块。
///
/// **它不产生模型可见的文字**：结果文本仍然由各工具自己拼。
pub(crate) fn record_diff(
    ctx: &ToolCtx<'_>,
    path: &Path,
    old: Option<&str>,
    new: Option<&str>,
) {
    let Some(buf) = ctx.diffs else {
        return;
    };
    let label = ctx
        .workspace
        .and_then(|ws| path.strip_prefix(ws.root()).ok())
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| display(path));
    buf.record(&label, old, new);
}

/// 取一段文字的开头 [`limits::OVERWRITE_PEEK`] 个字符，**不切开多字节字符**。
///
/// 截断了就**明说还有多少没显示**（和 `fs_read` 一个规矩）：不明说，用户会以为
/// 那个文件就这么长，然后对着一个看着眼熟的片段点下去。
pub(crate) fn peek(text: &str) -> String {
    if text.len() <= limits::OVERWRITE_PEEK {
        return text.to_string();
    }
    let mut end = limits::OVERWRITE_PEEK;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let shown = &text[..end];
    let rest = text[end..].chars().count();
    format!("{shown}\n\n……（后面还有 {rest} 个字符，这里只显示了开头。）")
}

/// 写到同目录下的临时文件，再 `rename` 过去。
///
/// 为什么不直接 `fs::write`：写到一半失败会留下半截文件，而它的名字看起来就是
/// 「写好了的那个」。`rename` 在同一卷内是原子的——用户要么看到完整的新文件，
/// 要么什么都看不到，不存在「写了一半」这个状态。
///
/// 临时文件也落在目标同目录（同一卷，`rename` 才可能是原子的），所以失败时会
/// **顺手删掉**它。进程被强杀的那一下会留下一个 `.kivai-…` 的残片，代价写在明面上：
/// 比半截正文冒充成品好得多。
pub(crate) fn write_atomically(path: &Path, content: &str) -> Result<(), ToolFailure> {
    write_bytes_atomically(path, content.as_bytes())
}

/// 和 [`write_atomically`] 同一条路，只是内容已经是字节（扩展的 base64/
/// `data_url` 写入用）。文本写入也走这里，免得两处各写一份临时文件逻辑。
pub(crate) fn write_bytes_atomically(path: &Path, content: &[u8]) -> Result<(), ToolFailure> {
    let dir = path.parent().ok_or_else(|| {
        ToolFailure::failed(format!(
            "「{}」没有上级目录，我不知道该往哪儿写。",
            display(path)
        ))
    })?;
    let tmp = dir.join(format!(".kivai-写到一半-{}.tmp", crate::db::new_id()));

    if let Err(e) = std::fs::write(&tmp, content) {
        let _ = std::fs::remove_file(&tmp);
        return Err(ToolFailure::failed(format!(
            "写 {} 时出错：{}",
            display(path),
            describe_io(&e)
        )));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        // 失败就把临时文件收走：留着一个 `.kivai-…tmp`，用户会来问那是什么。
        let _ = std::fs::remove_file(&tmp);
        return Err(ToolFailure::failed(format!(
            "把内容挪到 {} 时出错：{}",
            display(path),
            describe_io(&e)
        )));
    }
    Ok(())
}

/// 写文件之前跑守卫。
///
/// 必须在**弹框之前**调用：用户不该对着一个注定被拒的框点允许。两条规则：
///
/// - `mcp.json` 的 `permissions.allow` 不许由工具改（其它工作目录里的写不受影响）；
/// - 深度AI 关着时，`ExtensionTool` / `ExtensionPlugin` 下的扩展包一律不许写——
///   扩展创作属于深度AI，不是基础的文件写入（判据在 [`Workspace`]，这里只转达）。
pub(super) fn guard_config_write(
    ctx: &ToolCtx<'_>,
    path: &Path,
    new_text: &str,
) -> Result<(), ToolFailure> {
    let ws = ctx.ws()?;
    ws.guard_extension_write(path)?;
    if let Some(config) = ws.mcp_config() {
        mcp::config::check_tool_write(config, path, new_text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-fs-common-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn file(&self, rel: &str, body: &str) {
            let p = self.0.join(rel);
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(&p, body).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ws_of(tmp: &TempDir) -> Workspace {
        Workspace::new(&tmp.0).unwrap()
    }

    /// 同目录下的名字写错了：把同一目录里有什么带回去。
    #[test]
    fn a_missing_file_lists_its_siblings() {
        let tmp = TempDir::new("sibling");
        tmp.file("alpha.txt", "a");
        tmp.file("beta.txt", "b");
        let ws = ws_of(&tmp);

        let hint = sibling_hint_in(&ws, PermissionMode::Default, "gama.txt").unwrap();
        assert!(hint.contains("同一目录下有"), "{hint}");
        assert!(hint.contains("alpha.txt"), "{hint}");
        assert!(hint.contains("beta.txt"), "{hint}");
    }

    /// 中间某一级目录写错时，退到最近的现有目录，别只报「找不到」。
    #[test]
    fn a_missing_parent_walks_up_to_the_nearest_existing_dir() {
        let tmp = TempDir::new("walkup");
        tmp.file("src/main.rs", "fn main() {}");
        let ws = ws_of(&tmp);

        let hint = sibling_hint_in(&ws, PermissionMode::Default, "srcc/missing.txt").unwrap();
        assert!(hint.contains("最近的现有目录是「工作目录」"), "{hint}");
        assert!(hint.contains("src/"), "{hint}");
        assert!(!hint.contains("main.rs"), "只列到最近的目录就够：{hint}");
    }

    /// 大小写只差一点时给一句提醒（Windows 上打不开时常见）。
    #[test]
    fn a_case_only_mismatch_is_called_out() {
        let tmp = TempDir::new("case");
        tmp.file("Readme.md", "x");
        let ws = ws_of(&tmp);

        let hint = sibling_hint_in(&ws, PermissionMode::Default, "readme.md").unwrap();
        assert!(hint.contains("只差大小写"), "{hint}");
        assert!(hint.contains("Readme.md"), "{hint}");
    }

    /// 越界不能带目录内容——那是「不许看」，不是「名字写错了」。
    #[test]
    fn escaping_the_workspace_never_leaks_a_listing() {
        let tmp = TempDir::new("outside");
        tmp.file("inner/keep.txt", "x");
        tmp.file("secret.txt", "不该露出来");
        let ws = Workspace::new(&tmp.0.join("inner")).unwrap();

        let err = resolve_for_read_in(&ws, PermissionMode::Default, "../secret.txt").unwrap_err();
        assert!(matches!(err, ToolFailure::Denied(_)), "{err:?}");
        // 回显用户自己写的路径没问题；不能带的是目录内容。
        assert!(!err.message().contains("同一目录"), "{}", err.message());
        assert!(!err.message().contains("keep.txt"), "{}", err.message());
    }

    /// 不存在是 `Failed`（名字写错了可以改），不是 `Denied`。
    #[test]
    fn a_missing_path_is_failed_and_carries_the_hint() {
        let tmp = TempDir::new("failed");
        tmp.file("real.txt", "x");
        let ws = ws_of(&tmp);

        let err = resolve_for_read_in(&ws, PermissionMode::Default, "fake.txt").unwrap_err();
        assert!(matches!(err, ToolFailure::Failed(_)), "{err:?}");
        assert!(err.message().contains("找不到「fake.txt」"), "{}", err.message());
        assert!(err.message().contains("real.txt"), "{}", err.message());
    }
}
