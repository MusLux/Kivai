//! `kivai_list_dir` —— 列出一个目录里有什么。
//!
//! 这是最常被调的一个工具：模型想知道「这儿有什么」，就得先列一次。所以它的输出
//! 形状**规整**这件事比别的工具更要紧——模型对固定的列比对齐的自然语言描述
//! 解析得好得多，一段「这个目录里有三个文件夹，另外还有……」会被它数错。

use super::{Risk, Tool, ToolCtx, ToolLimits, arg_str_opt, human_size, limits};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub struct ListDir;

#[async_trait::async_trait]
impl Tool for ListDir {
    fn name(&self) -> &'static str {
        "kivai_list_dir"
    }

    fn description(&self) -> &'static str {
        "列出一个目录里的文件和子目录；不给 path 就是工作目录。\
         能看的范围：默认权限是工作目录、MCP 工具源码目录和 mcp.json 本身，\
         完全权限任意位置——别反复试外面的路径。看文件内容用 kivai_read_file。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要列的目录，相对或绝对路径都行；默认工作目录。"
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
            max_items: Some(limits::LIST_ENTRIES),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        // 不给 path 就是工作目录自己——这是最常被问的一句（「我这儿有什么」）
        let raw = arg_str_opt(args, "path").unwrap_or_else(|| ".".to_string());
        let dir = super::fs_common::resolve_for_read(ctx, &raw)?;

        if !dir.is_dir() {
            return Err(ToolFailure::failed(format!(
                "「{raw}」是一个文件，不是目录。要看它的内容请用 kivai_read_file。"
            )));
        }

        // 先把要显示的位置取出来。`dir` 马上要被 move 进闭包，之后就问不到 ctx 了。
        let location = display(&dir);

        // 读目录是同步的。这里用 spawn_blocking 包起来：目录项多的时候
        // （比如几万个文件的目录）`read_dir` 的每一次 `next()` 都可能落盘，
        // 直接在 async 上下文里跑会把整个运行时卡住。
        let cancel = ctx.cancel.clone();
        let entries = tokio::task::spawn_blocking(move || read_entries(&dir, &cancel))
            .await
            .map_err(|e| ToolFailure::failed(format!("列目录时出错：{e}")))??;

        Ok(render(&location, &raw, &entries))
    }
}

/// 列目录的结果。
#[derive(Debug, Default)]
pub struct Entries {
    /// 子目录名，排好序
    pub dirs: Vec<String>,
    /// 文件，排好序
    pub files: Vec<FileRow>,
    /// 到上限之后**又数到**了多少条（不是没列，是列不下）。
    /// 这个数是真数出来的，不是估的——见下面循环里为什么截断之后还要接着转。
    pub skipped: usize,
}

#[derive(Debug)]
pub struct FileRow {
    pub name: String,
    pub size: u64,
}

impl Entries {
    pub fn total(&self) -> usize {
        self.dirs.len() + self.files.len()
    }
}

/// **同步**地读一个目录。抽出来是为了能在测试里直接调，也为了交给
/// `spawn_blocking`——这个函数里可以做阻塞的事。
pub fn read_entries(dir: &Path, cancel: &CancellationToken) -> Result<Entries, ToolFailure> {
    let rd = std::fs::read_dir(dir).map_err(|e| {
        ToolFailure::failed(format!("打不开这个目录 {}：{}", display(dir), e))
    })?;

    let mut out = Entries::default();

    for entry in rd {
        // 用户按了 Esc 就收工，把手上的部分交出去。检查点必须在循环里——
        // 只在调用方 select 掉 future 的话，这个循环会一直扫到底。
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed(
                "用户中断了这次列目录。已经列到的部分不算数，需要的话重新调一次。",
            ));
        }

        let entry = match entry {
            Ok(e) => e,
            // 单个条目读不到（权限、刚好被删了）不该让整次列目录失败——跳过就是了，
            // 一个目录里有一两个读不动的条目很常见。
            Err(_) => continue,
        };

        if out.total() >= limits::LIST_ENTRIES {
            // 截断之后**继续数**，数出「还有多少条没给」。
            //
            // 这一步多花的时间很少：`read_dir` 取名字不落盘，真正贵的是下面那个
            // `metadata()`（每个都要一次系统调用）。而换来的是一句确定的
            // 「还有 312 条没给」而不是含糊的「还有更多」——含糊的说法会让模型
            // 判断不出「该缩小范围」还是「该换个工具」。
            out.skipped += 1;
            continue;
        }

        let name = entry.file_name().to_string_lossy().to_string();
        // `metadata()` 会跟着符号链接走，所以「链接到一个目录」也会被算成目录。
        // 这是想要的：模型关心的是「走进去会看到什么」。
        match entry.metadata() {
            Ok(md) if md.is_dir() => out.dirs.push(name),
            Ok(md) => out.files.push(FileRow {
                name,
                size: md.len(),
            }),
            // 断链（链接指向的目标没了）：跳过，别让模型以为那儿有个能读的东西
            Err(_) => continue,
        }
    }

    out.dirs.sort();
    out.files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 排成人（和模型）都看得懂的样子。
pub fn render(location: &str, raw: &str, e: &Entries) -> String {
    let mut out = String::new();
    out.push_str(&format!("目录：{location}\n"));
    if raw != "." {
        out.push_str(&format!("（这是路径「{raw}」指向的位置）\n"));
    }
    out.push_str(&format!(
        "共 {} 个子目录、{} 个文件：\n",
        e.dirs.len(),
        e.files.len()
    ));

    for d in &e.dirs {
        out.push_str(&format!("<目录>            {d}\n"));
    }
    for f in &e.files {
        out.push_str(&format!("<文件> {:>10}  {}\n", human_size(f.size), f.name));
    }

    if e.total() == 0 && e.skipped == 0 {
        // 空目录要被明确说出来。只留一行「共 0 个子目录、0 个文件」的话，
        // 模型有时会当成「这次调用没返回东西」而重试。
        out.push_str("（这个目录是空的）\n");
    }

    if e.skipped > 0 {
        // 截断必须明说。不明说的话模型会以为自己看到了全部，
        // 然后给出一个自信但错误的总结（「这个目录里只有 500 个文件」）。
        out.push_str(&format!(
            "\n⚠️ 这里**没有列完**：一次最多列 {} 条，现在给了你 {} 条，\
             还有 {} 条没给。\
             想继续看的话，改用 kivai_search_files 按名字找，或者指定一个更小的目录。",
            limits::LIST_ENTRIES,
            e.total(),
            e.skipped,
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use std::path::PathBuf;

    /// 一个临时工作目录。用完自己删。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-list-{tag}-{}",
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
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(&p).unwrap();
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

    #[tokio::test]
    async fn lists_dirs_and_files_in_a_stable_order() {
        let tmp = TempDir::new("order");
        tmp.file("b.txt", "2");
        tmp.file("a.txt", "1");
        tmp.dir("zdir");
        tmp.dir("adir");

        let ws = Workspace::new(&tmp.0).unwrap();
        // 只读工具：走 `reading`（它给的备份目录是空路径，见 `ToolCtx::reading`）
        let ctx = ToolCtx::reading(&ws, never());
        let out = ListDir.run(&serde_json::json!({}), &ctx).await.unwrap();

        // 目录在前、文件在后，各自按名字——乱序会让模型每次看到不一样的输出，
        // 于是同样的目录它可能给出不同的总结。
        let adir = out.find("adir").unwrap();
        let zdir = out.find("zdir").unwrap();
        let a = out.find("a.txt").unwrap();
        let b = out.find("b.txt").unwrap();
        assert!(adir < zdir, "目录之间要按名字排：{out}");
        assert!(zdir < a, "目录要排在文件前面：{out}");
        assert!(a < b, "文件之间要按名字排：{out}");
    }

    #[tokio::test]
    async fn an_empty_dir_says_so() {
        let tmp = TempDir::new("empty");
        let ws = Workspace::new(&tmp.0).unwrap();
        // 只读工具：走 `reading`（它给的备份目录是空路径，见 `ToolCtx::reading`）
        let ctx = ToolCtx::reading(&ws, never());
        let out = ListDir.run(&serde_json::json!({}), &ctx).await.unwrap();
        assert!(out.contains("空的"), "空目录要有一句明确的话：{out}");
    }

    #[tokio::test]
    async fn a_file_path_points_at_read_file_instead() {
        let tmp = TempDir::new("file");
        tmp.file("a.txt", "内容");
        let ws = Workspace::new(&tmp.0).unwrap();
        // 只读工具：走 `reading`（它给的备份目录是空路径，见 `ToolCtx::reading`）
        let ctx = ToolCtx::reading(&ws, never());
        let e = ListDir
            .run(&serde_json::json!({ "path": "a.txt" }), &ctx)
            .await
            .unwrap_err();
        assert!(
            e.message().contains("kivai_read_file"),
            "要指路到正确的工具：{}",
            e.message()
        );
    }

    /// 逃出工作目录要变成**拒绝**（而不是「失败」），因为这是策略挡下的，
    /// 一次都没执行过。区分这两种的用处见 `policy.rs`。
    #[tokio::test]
    async fn escaping_the_workspace_is_denied() {
        let tmp = TempDir::new("escape");
        let inner = tmp.dir("inner");
        let ws = Workspace::new(&inner).unwrap();
        // 只读工具：走 `reading`（它给的备份目录是空路径，见 `ToolCtx::reading`）
        let ctx = ToolCtx::reading(&ws, never());
        let e = ListDir
            .run(&serde_json::json!({ "path": ".." }), &ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(e, ToolFailure::Denied(_)),
            "白名单拦下必须是 Denied，不是 Failed：{e:?}"
        );
    }

    /// 目录项超过上限时必须**明说还有多少没给**。
    ///
    /// 不明说的话模型会以为看到了全部，然后给出一个自信但错误的总结
    /// （「这个目录里只有 N 个文件」）。这条测试锁的就是那句提示里必须有数。
    #[test]
    fn truncation_says_how_many_are_left() {
        let tmp = TempDir::new("trunc");
        let total = limits::LIST_ENTRIES + 37;
        for i in 0..total {
            tmp.file(&format!("f{i:05}.txt"), "x");
        }

        let e = read_entries(&tmp.0, &never()).unwrap();
        assert_eq!(e.total(), limits::LIST_ENTRIES, "列出的条数要卡在上限");
        assert_eq!(e.skipped, 37, "截断之后还要接着数，数出剩下的条数");

        let out = render("X", ".", &e);
        assert!(out.contains("还有 37 条没给"), "提示里要有确切的数：{out}");
        assert!(out.contains("没有列完"), "要明确说没列完：{out}");
    }

    /// `entries` 里的坏条目（权限不够、刚好被删）不该让整次列目录失败。
    #[test]
    fn one_bad_entry_does_not_fail_the_whole_listing() {
        let tmp = TempDir::new("badentry");
        tmp.file("a.txt", "1");
        // 建一个指向不存在位置的链接：它的 metadata() 会失败，但目录本身是好的。
        // Windows 上建不出链接就跳过这条（同 paths.rs 的做法）。
        let _ = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(tmp.0.join("broken-link"))
            .arg(tmp.0.join("并没有这个目录"))
            .output();

        let e = read_entries(&tmp.0, &never()).expect("坏条目不该让整次调用失败");
        assert!(e.files.iter().any(|f| f.name == "a.txt"), "好条目要照常列出");
    }

    /// 取消要真的从循环里出去。只在调用方 select 掉 future 是不够的——
    /// 用户按 Esc 后后台还在扫盘，界面上什么都看不出来。
    #[test]
    fn cancellation_stops_the_walk() {
        let tmp = TempDir::new("cancel");
        tmp.file("a.txt", "1");
        let cancel = CancellationToken::new();
        cancel.cancel();

        let e = read_entries(&tmp.0, &cancel).unwrap_err();
        assert!(
            e.message().contains("中断"),
            "取消要报一句能被识别的提示：{}",
            e.message()
        );
    }

    /// 大小要显示成人话，不是一串字节数。
    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(human_size(12), "12 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 MB");
    }
}
