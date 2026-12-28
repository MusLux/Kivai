//! `kivai_search_files` —— 按**名字**在工作目录下找文件。
//!
//! ## 为什么只按名字，不按内容
//!
//! 按内容搜（grep）要读每一个文件的每一行，代价是「名字搜」的一百倍以上，而且
//! 中文 Windows 上一大半文件是 GBK，搜出来的位置对不上原文。更麻烦的是它会让
//! 模型养成「先 grep 一下」的习惯，而在这个场景里模型想要的多半是「那个配置文件
//! 在哪」，按名字就够了。
//!
//! 内容搜索走另一个工具 [`super::fs_grep`]：它要读每一个文件、还要处理编码，
//! 和这里按目录项找是两条完全不同的成本曲线，硬塞进一个工具只会让闸门说不清。
//!
//! ## 两道闸
//!
//! [`limits::SEARCH_RESULTS`] 封的是**产出**（够喂给模型了就行），
//! [`limits::SEARCH_VISIT`] 封的是**遍历本身**——只封产出的话，一个三十万条目录的
//! 目录能让它跑上好几分钟，而用户看到的只是界面不动。两道闸都要有，而且
//! **哪一个先到都要说出来**：前者是「结果不全，缩小范围」，后者是「根本没找完」。

use super::{Risk, Tool, ToolCtx, ToolLimits, arg_str, arg_str_opt, human_size, limits};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub struct SearchFiles;

pub(crate) use crate::deep::skip_dirs::SKIP_DIRS;

#[async_trait::async_trait]
impl Tool for SearchFiles {
    fn name(&self) -> &'static str {
        "kivai_search_files"
    }

    fn description(&self) -> &'static str {
        "在目录下按**文件名**找东西，不区分大小写，名字出现在文件名里就算命中。\
         能搜的范围：默认权限是工作目录、MCP 工具源码目录和 mcp.json 本身，\
         完全权限任意位置。自动跳过 .git / node_modules / target 这类目录。\
         一次最多给 200 项、翻 2 万个条目，到上限会告诉你。\
         按内容找用 kivai_grep；不知道名字就先 kivai_list_dir 看目录。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "要找的名字，大小写不敏感，出现在文件名里就算命中（如 readme 匹配 README.md）。"
                },
                "path": {
                    "type": "string",
                    "description": "从哪个目录开始找，默认工作目录。"
                }
            },
            "required": ["name"]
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
            max_items: Some(limits::SEARCH_RESULTS),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let needle = arg_str(args, "name")?;
        let raw = arg_str_opt(args, "path").unwrap_or_else(|| ".".to_string());

        let from = super::fs_common::resolve_for_read(ctx, &raw)?;
        if !from.is_dir() {
            return Err(ToolFailure::failed(format!(
                "「{raw}」是一个文件，不是目录，没法从它开始搜。"
            )));
        }

        let location = display(&from);
        let cancel = ctx.cancel.clone();
        let needle_lower = needle.to_lowercase();
        let root = from.clone();
        let report =
            tokio::task::spawn_blocking(move || walk(&root, &needle_lower, &cancel))
                .await
                .map_err(|e| ToolFailure::failed(format!("搜索时出错：{e}")))??;

        Ok(render(&location, &needle, &report))
    }
}

/// 一条命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// 相对搜索起点的路径，用来给模型看的
    pub path: String,
    pub dir: bool,
    pub size: u64,
}

/// 遍历为什么停下来的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// 命中数到顶了
    Results,
    /// 翻的条目数到顶了
    Visits,
}

#[derive(Debug, Default)]
pub struct Report {
    pub hits: Vec<Found>,
    /// 一共翻了多少个条目
    pub visited: usize,
    /// 没停就是 `None`（搜干净了）。停了的两种原因见 [`Stop`]——**必须分开**：
    /// 「结果给到 200 条就停」和「翻了两万条都没搜完」对用户是两件事，
    /// 一个是「你缩小点范围」，另一个是「这个目录大得不正常」。
    pub stopped_by: Option<Stop>,
}

/// **同步**地走一遍目录树。抽出来是为了能在测试里直接调。
pub fn walk(root: &Path, needle_lower: &str, cancel: &CancellationToken) -> Result<Report, ToolFailure> {
    let mut stack = vec![root.to_path_buf()];
    let mut out = Report::default();

    while let Some(dir) = stack.pop() {
        // 检查点要在循环里。只在调用方 select 掉 future 的话，这里的遍历
        // 会一直跑到访问上限为止——用户按了 Esc，后台还在占着目录 IO。
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed(
                "用户中断了这次搜索。已经找到的部分不算数，需要的话重新搜一次。",
            ));
        }

        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            // 整个目录读不动（权限）就跳过它，别让一次搜索全废
            Err(_) => continue,
        };

        for entry in rd {
            if cancel.is_cancelled() {
                return Err(ToolFailure::failed("用户中断了这次搜索。"));
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            out.visited += 1;
            if out.visited > limits::SEARCH_VISIT {
                out.stopped_by = Some(Stop::Visits);
                break;
            }

            let name = entry.file_name().to_string_lossy().to_string();
            // metadata 失败（断链、权限）就当普通文件处理：名字对上了照样报给它，
            // 大小写 0 就是了。为这个跳过一条真的命中不值得。
            let md = entry.metadata().ok();
            let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);

            if is_dir && SKIP_DIRS.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                continue;
            }

            if name.to_lowercase().contains(needle_lower) {
                let full = entry.path();
                let rel = full
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| display(&full));
                out.hits.push(Found {
                    path: rel,
                    dir: is_dir,
                    size: md.as_ref().map(|m| m.len()).unwrap_or(0),
                });
                if out.hits.len() >= limits::SEARCH_RESULTS {
                    out.stopped_by = Some(Stop::Results);
                    break;
                }
            }

            if is_dir {
                stack.push(entry.path());
            }
        }

        if out.stopped_by.is_some() {
            break;
        }
    }

    // 排一下序。遍历顺序取决于目录项的返回顺序（文件系统说了算），不排的话
    // 同一个目录搜两次可能给出两种顺序——模型会以为目录变了。
    out.hits.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

pub fn render(location: &str, needle: &str, r: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!("在 {location} 下按名字找「{needle}」：\n"));

    if r.hits.is_empty() {
        out.push_str(&format!(
            "**一个都没找到**（翻过 {} 个条目）。\
             名字可能不一样，或者它在被跳过的目录里（.git / node_modules / target 等）。\
             换个短一点的名字再试，或者用 kivai_list_dir 看看目录里都有什么。\n",
            r.visited
        ));
    } else {
        out.push_str(&format!("找到 {} 项：\n", r.hits.len()));
        for h in &r.hits {
            if h.dir {
                out.push_str(&format!("<目录>            {}\n", h.path));
            } else {
                out.push_str(&format!("<文件> {:>10}  {}\n", human_size(h.size), h.path));
            }
        }
    }

    match r.stopped_by {
        // 截断必须明说，而且**两种原因要分开说**：「结果够了就停」和
        // 「翻到上限都没翻完」在模型那边要引出完全不同的下一步。
        Some(Stop::Results) => out.push_str(&format!(
            "\n⚠️ **结果没给全**：一次最多给 {} 项，这儿正好给满了，后面还有。\
             把名字写长一点、或者指定一个更小的 path，能收窄一些。",
            limits::SEARCH_RESULTS
        )),
        Some(Stop::Visits) => out.push_str(&format!(
            "\n⚠️ **没搜完**：翻到 {} 个条目就停了（没翻到的不算）。\
             这个目录大得不正常，指定一个更小的 path 再搜。",
            limits::SEARCH_VISIT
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
                "kivai-search-{tag}-{}",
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

    fn ctx_of<'a>(ws: &'a Workspace) -> ToolCtx<'a> {
        ToolCtx::reading(ws, never())
    }

    /// 基本功能：子目录里的也要找得到，大小写不敏感。
    #[tokio::test]
    async fn finds_files_in_subdirs_case_insensitively() {
        let tmp = TempDir::new("basic");
        tmp.file("a/README.md", "x");
        tmp.file("a/b/deep/readme.txt", "x");
        tmp.file("a/other.rs", "x");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = SearchFiles
            .run(&serde_json::json!({ "name": "readme" }), &ctx_of(&ws))
            .await
            .unwrap();

        assert!(out.contains("a/README.md"), "{out}");
        assert!(out.contains("a/b/deep/readme.txt"), "{out}");
        assert!(!out.contains("other.rs"), "不相干的别混进来：{out}");
        assert!(out.contains("找到 2 项"), "{out}");
    }

    /// 名字用 `/` 分隔，不是 Windows 的 `\`。
    ///
    /// 反斜杠到了 JSON 里要写两遍、模型经常忘了转义，于是整条参数变成非法 JSON。
    /// 统一成 `/` 是躲开这个坑，不是洁癖。
    #[tokio::test]
    async fn paths_use_forward_slashes() {
        let tmp = TempDir::new("slash");
        tmp.file("x/y/target-name.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = SearchFiles
            .run(&serde_json::json!({ "name": "target-name" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("x/y/target-name.txt"), "{out}");
        assert!(!out.contains(r"x\y"), "别用反斜杠：{out}");
    }

    /// 那些固定名字的大目录必须被跳过——不跳的话一次搜索会被
    /// `node_modules` 吃光预算，模型拿到的是 200 个 `index.js`。
    #[tokio::test]
    async fn noisy_directories_are_skipped() {
        let tmp = TempDir::new("skip");
        tmp.file("node_modules/index.js", "x");
        tmp.file(".git/index", "x");
        tmp.file("target/index", "x");
        tmp.file("bin/index", "x");
        tmp.file("obj/index.cs", "x");
        tmp.file("src/index.ts", "x");
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = SearchFiles
            .run(&serde_json::json!({ "name": "index" }), &ctx_of(&ws))
            .await
            .unwrap();

        assert!(out.contains("src/index.ts"), "{out}");
        assert!(!out.contains("node_modules"), "要跳过 node_modules：{out}");
        assert!(!out.contains(".git"), "要跳过 .git：{out}");
        assert!(!out.contains("target/"), "要跳过 target：{out}");
        assert!(!out.contains("bin/"), "C# 的 bin 是生成物，要跳过：{out}");
        assert!(!out.contains("obj/"), "C# 的 obj 是生成物，要跳过：{out}");
    }

    /// 命中到上限时要明说「结果没给全」。
    #[test]
    fn too_many_hits_says_the_list_is_incomplete() {
        let tmp = TempDir::new("many");
        let total = limits::SEARCH_RESULTS + 20;
        for i in 0..total {
            tmp.file(&format!("hit-{i:04}.txt"), "x");
        }
        let r = walk(&tmp.0, "hit", &never()).unwrap();

        assert_eq!(r.hits.len(), limits::SEARCH_RESULTS);
        assert_eq!(r.stopped_by, Some(Stop::Results));
        let out = render("X", "hit", &r);
        assert!(out.contains("结果没给全"), "{out}");
    }

    /// 翻到访问上限也要明说——而且**要和上一种说成不同的话**。
    ///
    /// 两种混成一句的话，模型没法判断该「缩小范围重搜」还是「这目录有毛病」。
    #[test]
    fn hitting_the_visit_cap_reads_differently_from_hitting_the_result_cap() {
        let tmp = TempDir::new("visits");
        // 造一堆名字都对不上的目录项，把访问预算吃光
        let n = limits::SEARCH_VISIT + 50;
        for i in 0..n {
            tmp.file(&format!("nomatch{i:06}.bin"), "x");
        }
        let r = walk(&tmp.0, "这个名字一定没有", &never()).unwrap();

        assert!(r.hits.is_empty(), "一个都不该命中");
        assert_eq!(r.stopped_by, Some(Stop::Visits));
        let out = render("X", "这个名字一定没有", &r);
        assert!(out.contains("没搜完"), "{out}");
        assert!(!out.contains("结果没给全"), "两种截断不能混：{out}");
    }

    /// 一个都没找到时要说清「找过了、真没有」，并给下一步。
    /// 只返回一个空列表的话模型多半会原样重试。
    #[tokio::test]
    async fn no_hits_says_it_looked_and_gives_a_next_step() {
        let tmp = TempDir::new("none");
        tmp.file("a.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = SearchFiles
            .run(&serde_json::json!({ "name": "zzz" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("一个都没找到"), "{out}");
        assert!(out.contains("kivai_list_dir"), "要给下一步：{out}");
    }

    /// 从子目录开始搜：结果里的路径是**相对那个子目录**的。
    #[tokio::test]
    async fn searching_from_a_subdir_reports_relative_paths() {
        let tmp = TempDir::new("subdir");
        tmp.file("a/one.txt", "x");
        tmp.file("b/two.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        let out = SearchFiles
            .run(&serde_json::json!({ "name": "txt", "path": "a" }), &ctx_of(&ws))
            .await
            .unwrap();
        assert!(out.contains("one.txt"), "{out}");
        assert!(!out.contains("two.txt"), "起点之外的别混进来：{out}");
    }

    #[tokio::test]
    async fn escaping_the_workspace_is_denied() {
        let tmp = TempDir::new("escape");
        let inner = tmp.dir("inner");
        let ws = Workspace::new(&inner).unwrap();
        let e = SearchFiles
            .run(&serde_json::json!({ "name": "x", "path": ".." }), &ctx_of(&ws))
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
    }

    #[test]
    fn cancellation_stops_the_walk() {
        let tmp = TempDir::new("cancel");
        tmp.file("a.txt", "x");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let e = walk(&tmp.0, "a", &cancel).unwrap_err();
        assert!(e.message().contains("中断"), "{}", e.message());
    }
}
