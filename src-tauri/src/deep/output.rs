//! 产出：模型**显式登记**给用户的成果文件/目录。
//!
//! 产出系统是交付物的唯一登记处：消息结果区、右侧产出列表都只渲染这张表里的
//! 记录；工具轨迹里的 `artifact` 只留在工具记录和定位按钮里，不再自己变成结果
//! 卡片。媒体工具标记 `deliver: true` 时也投递到同一个 [`OutputBuffer`]。
//! ## 产出不是工具轨迹
//!
//! 唯一沾边的数据是 `messages.tools_json` 里的路径（读过谁、写过谁、打开过谁）。
//! 消息结果区不是「工具轨迹回放」：读文件是**参考**，写文件是**动作**，
//! 产出是**给用户留下的成果**。从轨迹里猜的话，模型读两个文件回答问题，面板上
//! 就会冒出两件「产出」，用户点开发现是自己本来就有的东西——这个功能就再也没
//! 人信了。
//!
//! 所以产生动作只有一个：模型在写完、确认成功后**再调一次 `kivai_output`**，
//! 给出路径和标题。哪个写入算产出、概要写什么，由这一次声明回答，不由我们猜。
//!
//! ## 一轮里先攒着，落库时才带消息 id
//!
//! 工具执行时还不知道这一轮的助手消息 id（正文生成完才有，空正文时甚至没有）。
//! 所以工具只往 [`OutputBuffer`] 里投草稿，`deep::commands` 在 `save_assistant`
//! 之后把草稿连同消息 id 一起写库。这也让工具保持**不碰数据库**——离线单测
//! 不需要造一个 AppState。
//!
//! ## 全局一张表
//!
//! 产出记录不按会话隔离：用户 2026-10-19 定的是一个总列表。会话删了、`/clear`
//! 了，记录都留着——磁盘上的文件又没消失。只有用户自己点「移除记录」才删行，
//! 而且**不删文件**。

use crate::domain::OutputKind;
use crate::tools::{OutputDraft, OutputSink, ToolFailure};
use std::path::Path;
use std::sync::Mutex;

/// 一轮最多登记几件。超过的让模型改成登记整个目录——一条条登记中间文件不是
/// 用户想看到的列表。
pub const MAX_PER_TURN: usize = 20;

/// 标题/介绍的上限。超了直接拒绝，让模型自己压缩：截断的话界面上会留下半句话。
pub const MAX_TITLE_CHARS: usize = 60;
pub const MAX_SUMMARY_CHARS: usize = 200;

/// 本轮攒下来的草稿。同一个路径再登记一次就覆盖（标题可能改了），不重复占位。
#[derive(Default)]
pub struct OutputBuffer {
    items: Mutex<Vec<OutputDraft>>,
}

impl OutputBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取走全部草稿。取过之后缓冲就空了（一轮只落一次库）。
    pub fn drain(&self) -> Vec<OutputDraft> {
        self.items
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }
}

impl OutputSink for OutputBuffer {
    fn offer(&self, draft: OutputDraft) -> Result<(), ToolFailure> {
        let mut items = self
            .items
            .lock()
            .map_err(|_| ToolFailure::failed("产出登记缓冲坏了，这一件没记上。"))?;
        if let Some(slot) = items.iter_mut().find(|d| d.path_key == draft.path_key) {
            *slot = draft;
            return Ok(());
        }
        if items.len() >= MAX_PER_TURN {
            return Err(ToolFailure::failed(format!(
                "这一轮已经登记了 {MAX_PER_TURN} 件产出，太多了。\
                 如果是一批文件，把整个目录登记成一件；中间文件、临时文件不要登记。"
            )));
        }
        items.push(draft);
        Ok(())
    }
}

/// 把攒下来的草稿写进全局 `outputs` 表。
///
/// 落库前再确认一次文件还在：模型登记之后、这一轮结束之前，用户完全可能把
/// 那个文件挪走。列表里不该留下点开才报错的死链。
pub fn persist(
    conn: &rusqlite::Connection,
    session_id: &str,
    message_id: Option<&str>,
    drafts: &[OutputDraft],
) -> crate::error::Result<()> {
    for d in drafts {
        if !Path::new(&d.path).exists() {
            continue;
        }
        crate::db::upsert_output(
            conn,
            session_id,
            message_id,
            d.kind,
            &d.title,
            d.summary.as_deref(),
            &d.path,
            &d.path_key,
        )?;
    }
    Ok(())
}

/// 去重键：规范化后的路径、统一分隔符、小写。
///
/// 大小写不敏感是 Windows 的事实：`C:\Out\a.txt` 和 `c:\out\A.TXT` 是同一个文件，
/// 按字符串去重的话会留下两行，用户点开发现是同一份。
pub fn key_of(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

/// 从磁盘现状判断这是文件还是目录。调用方已经确认路径存在。
pub fn kind_of(path: &Path) -> OutputKind {
    if path.is_dir() {
        OutputKind::Dir
    } else {
        OutputKind::File
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(path: &str, title: &str) -> OutputDraft {
        OutputDraft {
            kind: OutputKind::File,
            title: title.into(),
            summary: None,
            path: path.into(),
            path_key: key_of(Path::new(path)),
        }
    }

    #[test]
    fn the_same_path_is_replaced_not_duplicated() {
        let buf = OutputBuffer::new();
        buf.offer(draft(r"C:\out\a.txt", "旧标题")).unwrap();
        buf.offer(draft(r"c:\OUT\A.TXT", "新标题")).unwrap();
        let items = buf.drain();
        assert_eq!(items.len(), 1, "同一个文件只能占一行：{items:?}");
        assert_eq!(items[0].title, "新标题");
    }

    #[test]
    fn too_many_in_one_turn_is_refused_with_a_way_out() {
        let buf = OutputBuffer::new();
        for i in 0..MAX_PER_TURN {
            buf.offer(draft(&format!(r"C:\out\{i}.txt"), "x")).unwrap();
        }
        let e = buf
            .offer(draft(r"C:\out\last.txt", "x"))
            .expect_err("超过上限要拒绝");
        assert!(e.message().contains("整个目录"), "{}", e.message());
        assert_eq!(buf.drain().len(), MAX_PER_TURN);
    }

    #[test]
    fn keys_ignore_case_and_separator_style() {
        assert_eq!(key_of(Path::new(r"C:\Out\A.TXT")), key_of(Path::new("C:/out/a.txt")));
    }
}
