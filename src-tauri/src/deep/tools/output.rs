//! `kivai_output` —— 把一件已经做好的东西**登记**到「产出」列表里。
//!
//! ## 为什么是模型显式登记，而不是从工具轨迹里猜
//!
//! 轨迹里的路径分不清「我读来参考的」和「我留给用户的」：读两个文件回答问题，
//! 轨迹里就有两个路径，猜的话面板上会冒出两件用户本来就有的东西。所以哪个写入
//! 算产出、它该叫什么名字，只有模型知道——它刚做完那件事。这个工具就是那一次
//! **声明**。完整理由见 [`crate::deep::output`] 顶上那段。
//!
//! ## 为什么不需要用户确认
//!
//! 它不碰用户的磁盘：文件是**别的工具**（且用户已经在那个确认框里点过允许）写
//! 出来的，这个工具只往 Kivai 自己的库里记一行。给它加一道确认框，只会训练用户
//! 无脑点允许——消耗的是写文件那道闸门的注意力。
//!
//! ## 为什么只认允许范围里**已经存在**的东西
//!
//! 路径要能点开才有意义。模型编一个不存在的路径登记进来，列表里就是一行点开报错
//! 的死链；用户会以为是 Kivai 弄丢了他的文件。所以这里要求路径当下就存在，而且
//! 在允许范围里（和读工具同一道 [`Workspace::resolve`](crate::deep::paths::Workspace)）。
//!
//! 可执行文件和脚本也**不许**登记：点开会运行它。这条判据和 `kivai_open` 共用
//! [`opener::blocked_ext`]，不各写一份。

use super::{Risk, Tool, ToolCtx, arg_str, arg_str_opt};
use crate::deep::output::{MAX_SUMMARY_CHARS, MAX_TITLE_CHARS, key_of, kind_of};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use crate::deep::tools::opener;
use crate::tools::OutputDraft;
use crate::workspace::PathError;
use serde_json::{Value, json};

pub struct Output;

impl Output {
    /// 解析并校验一次登记。`run()` 里只有这一处算「登记的是什么」。
    fn draft_of(args: &Value, ctx: &ToolCtx<'_>) -> Result<OutputDraft, ToolFailure> {
        let raw = arg_str(args, "path")?;
        let title = arg_str(args, "title")?;
        let summary = arg_str_opt(args, "summary");

        // 标题和介绍先查：它们和路径无关，用户先看到的也是它们。
        let title_len = title.chars().count();
        if title_len > MAX_TITLE_CHARS {
            return Err(ToolFailure::failed(format!(
                "标题有 {title_len} 个字，最多 {MAX_TITLE_CHARS} 个。\
                 产出列表只有一行给标题，请压缩成一句短的。"
            )));
        }
        if let Some(s) = &summary {
            let len = s.chars().count();
            if len > MAX_SUMMARY_CHARS {
                return Err(ToolFailure::failed(format!(
                    "介绍有 {len} 个字，最多 {MAX_SUMMARY_CHARS} 个。\
                     请压成一两句话，细节留在正文里说。"
                )));
            }
        }

        // 路径当下必须存在——列表里不该有点开报错的死链。
        //
        // 这里把「找不到」换成一句对登记有用的说法：`resolve` 原本那句只说了
        // 「找不到」，模型不知道该先做文件。**越界仍然原样交给它**——那是 `Denied`，
        // 和「还没做出来」是两种完全不同的结论，不能混成一句话。
        let target = match ctx.ws()?.resolve_scoped(&raw, ctx.mode) {
            Ok(p) => p,
            // `resolve` 现在不会返回 `ExtensionOff`（那条守卫只在写文件之前跑），
            // 但枚举是共用的——当成策略拒绝原样交出去，方向仍然是对的。
            Err(
                e @ (PathError::Outside { .. }
                | PathError::ExtensionOff { .. }
                | PathError::ExtensionDocsUnread { .. }
                | PathError::ReadOnly { .. }),
            ) => return Err(e.into()),
            Err(PathError::Bad { .. }) => {
                return Err(ToolFailure::failed(format!(
                    "「{raw}」现在不存在，没法登记成产出。先把文件做出来，再登记。"
                )))
            }
        };
        if let Some(ext) = opener::blocked_ext(&target) {
            return Err(ToolFailure::denied(format!(
                "「{}」是 .{ext} 文件，点开会运行它，不能放进产出列表。\
                 如果它是你刚做出来的，直接把路径告诉用户。",
                display(&target)
            )));
        }

        Ok(OutputDraft {
            kind: kind_of(&target),
            title,
            summary,
            path: display(&target),
            path_key: key_of(&target),
        })
    }
}

#[async_trait::async_trait]
impl Tool for Output {
    fn name(&self) -> &'static str {
        "kivai_output"
    }

    fn description(&self) -> &'static str {
        // 什么时候该登记、哪些不该登记，系统提示的 `OUTPUT_ADDON` 每轮都在；
        // 这里只留调用本身要知道的事。
        "把**已经做好**的成果登记到「产出」，用户能在产出列表和当前消息结果区点开。\
         只登记权限范围内**已经存在**的文件或目录，只留真正要保留的，一次一件。\
         可执行文件和脚本不许登记（点开等于运行）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要登记的文件或目录（相对或绝对路径），必须已存在；\
                                   目录按「打开文件夹」处理。"
                },
                "title": {
                    "type": "string",
                    "description": "显示名（≤60 字），写「给谁用的什么」，别写路径。"
                },
                "summary": {
                    "type": "string",
                    "description": "可选介绍（≤200 字）：里面是什么、怎么用。"
                }
            },
            "required": ["path", "title"]
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        // 只往 Kivai 自己的库里记一行，不碰用户磁盘。
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        // 它不碰用户的电脑：落库是 Kivai 自己的事，文件早就由别的工具写好了。
        Risk::Read
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let sink = ctx.outputs.ok_or_else(|| {
            ToolFailure::failed("这一轮没有产出列表可登记（应用内部没接上），告诉用户直接看文件就好。")
        })?;
        let draft = Self::draft_of(args, ctx)?;
        let path = draft.path.clone();
        let title = draft.title.clone();
        sink.offer(draft)?;
        Ok(format!(
            "已经登记到「产出」：{title} → {path}\n\
             用户能在应用的产出列表和当前消息的结果区看到并点开它。"
        ))
    }
}

/// 给 `kivai_output` 的测试用：一个只记在内存里的 sink。生产实现是
/// `deep::output::OutputBuffer`，两者都实现了同一个 trait。
#[cfg(test)]
pub(crate) struct RecordingSink(pub std::sync::Mutex<Vec<OutputDraft>>);

#[cfg(test)]
impl RecordingSink {
    pub(crate) fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }
    pub(crate) fn items(&self) -> Vec<OutputDraft> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl crate::tools::OutputSink for RecordingSink {
    fn offer(&self, draft: OutputDraft) -> Result<(), ToolFailure> {
        self.0.lock().unwrap().push(draft);
        Ok(())
    }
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
                "kivai-output-tool-{tag}-{}",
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

    fn ctx_of<'a>(
        ws: &'a Workspace,
        sink: &'a RecordingSink,
    ) -> ToolCtx<'a> {
        ToolCtx {
            workspace: Some(ws),
            mode: crate::permission::PermissionMode::Default,
            cancel: tokio_util::sync::CancellationToken::new(),
            backup_dir: std::path::Path::new(""),
            apps: &[],
            outputs: Some(sink),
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

    #[tokio::test]
    async fn a_written_file_is_registered_with_title_and_summary() {
        let tmp = TempDir::new("ok");
        tmp.file("报告.md", "# 报告");
        let ws = Workspace::new(&tmp.0).unwrap();
        let sink = RecordingSink::new();

        let out = Output
            .run(
                &json!({ "path": "报告.md", "title": "季度报告", "summary": "给老板看的那份" }),
                &ctx_of(&ws, &sink),
            )
            .await
            .unwrap();

        let items = sink.items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "季度报告");
        assert_eq!(items[0].summary.as_deref(), Some("给老板看的那份"));
        assert_eq!(items[0].kind, crate::domain::OutputKind::File);
        assert!(items[0].path.ends_with("报告.md"), "{}", items[0].path);
        assert!(out.contains("季度报告"), "{out}");
    }

    #[tokio::test]
    async fn a_directory_is_registered_as_a_folder() {
        let tmp = TempDir::new("dir");
        tmp.dir("成品");
        let ws = Workspace::new(&tmp.0).unwrap();
        let sink = RecordingSink::new();

        Output
            .run(&json!({ "path": "成品", "title": "成品目录" }), &ctx_of(&ws, &sink))
            .await
            .unwrap();
        assert_eq!(sink.items()[0].kind, crate::domain::OutputKind::Dir);
    }

    #[tokio::test]
    async fn a_missing_path_is_refused_so_the_list_has_no_dead_links() {
        let tmp = TempDir::new("missing");
        let ws = Workspace::new(&tmp.0).unwrap();
        let sink = RecordingSink::new();

        let e = Output
            .run(&json!({ "path": "没有这个.md", "title": "x" }), &ctx_of(&ws, &sink))
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("不存在"), "{}", e.message());
        assert!(sink.items().is_empty());
    }

    #[tokio::test]
    async fn escaping_the_workspace_is_denied() {
        let tmp = TempDir::new("escape");
        let inner = tmp.dir("inner");
        tmp.file("外面的.txt", "x");
        let ws = Workspace::new(&inner).unwrap();
        let sink = RecordingSink::new();

        let e = Output
            .run(&json!({ "path": "../外面的.txt", "title": "x" }), &ctx_of(&ws, &sink))
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(sink.items().is_empty());
    }

    #[tokio::test]
    async fn executables_cannot_be_registered() {
        let tmp = TempDir::new("exe");
        tmp.file("setup.exe", "MZ");
        tmp.file("run.bat", "@echo off");
        let ws = Workspace::new(&tmp.0).unwrap();
        let sink = RecordingSink::new();

        for name in ["setup.exe", "run.bat"] {
            let e = Output
                .run(&json!({ "path": name, "title": "x" }), &ctx_of(&ws, &sink))
                .await
                .unwrap_err();
            assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        }
        assert!(sink.items().is_empty(), "一个都不该登记上");
    }

    #[tokio::test]
    async fn a_title_is_required_and_bounded() {
        let tmp = TempDir::new("title");
        tmp.file("a.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        let sink = RecordingSink::new();

        let e = Output
            .run(&json!({ "path": "a.txt" }), &ctx_of(&ws, &sink))
            .await
            .unwrap_err();
        assert!(e.message().contains("title"), "{}", e.message());

        let long = "长".repeat(MAX_TITLE_CHARS + 1);
        let e = Output
            .run(&json!({ "path": "a.txt", "title": long }), &ctx_of(&ws, &sink))
            .await
            .unwrap_err();
        assert!(e.message().contains("最多"), "{}", e.message());
        assert!(sink.items().is_empty());
    }

    #[tokio::test]
    async fn too_long_a_summary_is_refused_not_truncated() {
        let tmp = TempDir::new("summary");
        tmp.file("a.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        let sink = RecordingSink::new();

        let long = "介".repeat(MAX_SUMMARY_CHARS + 1);
        let e = Output
            .run(
                &json!({ "path": "a.txt", "title": "x", "summary": long }),
                &ctx_of(&ws, &sink),
            )
            .await
            .unwrap_err();
        assert!(e.message().contains("最多"), "{}", e.message());
        assert!(sink.items().is_empty(), "超长要整条拒绝，不能截断后登记");
    }

    #[tokio::test]
    async fn without_a_sink_it_says_so_instead_of_panicking() {
        let tmp = TempDir::new("nosink");
        tmp.file("a.txt", "x");
        let ws = Workspace::new(&tmp.0).unwrap();
        let ctx = ToolCtx {
            workspace: Some(&ws),
            mode: crate::permission::PermissionMode::Default,
            cancel: tokio_util::sync::CancellationToken::new(),
            backup_dir: std::path::Path::new(""),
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
        };
        let e = Output
            .run(&json!({ "path": "a.txt", "title": "x" }), &ctx)
            .await
            .unwrap_err();
        assert!(e.message().contains("产出"), "{}", e.message());
    }

    #[test]
    fn it_never_asks_the_user() {
        assert!(!Output.needs_confirmation());
        assert_eq!(Output.risk(), Risk::Read);
    }
}
