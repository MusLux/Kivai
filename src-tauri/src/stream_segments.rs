//! 把 provider 的规范化内容事件落成「有序段落 + UI 事件」。
//!
//! provider 只认识 [`ContentEvent`]，每个响应内部从 0 开始编号；这里负责三件事：
//!
//! 1. 加上整轮的全局块号，转成 `StreamEvent` 发给界面；
//! 2. 同时攒一份 [`MessageSegment`]，正常结束和流中途失败都能交出来；
//! 3. 流意外断掉时，给还开着的块补一个权威 `*End`，前端不会少收一个收口。
//!
//! 为什么不在 provider 里直接发 UI 事件：那样一段流读到一半出错时，已经生成的
//! 段落结构跟着错误一起丢了，落库只剩半截正文，重开后又退回旧布局。

use crate::domain::{ContentEvent, MessageSegment, StreamEvent};
use std::collections::BTreeMap;
use tauri::ipc::Channel;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    Text,
    Thinking,
    Tool,
}

struct ToolAcc {
    id: String,
    name: String,
    arguments: String,
}

pub struct SegmentStream<'a> {
    tx: &'a Channel<StreamEvent>,
    base: usize,
    segments: BTreeMap<usize, MessageSegment>,
    open: BTreeMap<usize, OpenKind>,
    tools: BTreeMap<usize, ToolAcc>,
}

impl<'a> SegmentStream<'a> {
    pub fn new(base: usize, tx: &'a Channel<StreamEvent>) -> Self {
        Self {
            tx,
            base,
            segments: BTreeMap::new(),
            open: BTreeMap::new(),
            tools: BTreeMap::new(),
        }
    }

    fn block(&self, index: usize) -> usize {
        self.base + index
    }

    fn send(&self, event: StreamEvent) {
        let _ = self.tx.send(event);
    }

    /// 给适配器握手阶段用的状态提示通道。
    ///
    /// 降级重试发生在**第一个内容事件之前**，这时 `sink` 已经可变借走了
    /// `SegmentStream`，不能再经 `push` 发状态。这里直接克隆底层 Channel，
    /// 拿一个独立的 `FnMut` 回调出去；`""` 表示清空提示。
    pub fn status_notifier(&self) -> impl FnMut(&str) + Send + 'static {
        let tx = self.tx.clone();
        move |text| {
            let _ = tx.send(StreamEvent::Status {
                text: text.to_string(),
            });
        }
    }

    pub fn push(&mut self, ev: ContentEvent) {
        match ev {
            ContentEvent::TextStart { index } => {
                self.segments
                    .insert(index, MessageSegment::Text { text: String::new() });
                self.open.insert(index, OpenKind::Text);
                self.send(StreamEvent::TextStart {
                    block: self.block(index),
                });
            }
            ContentEvent::TextDelta { index, text } => {
                match self.segments.get_mut(&index) {
                    Some(MessageSegment::Text { text: t }) => t.push_str(&text),
                    _ => {
                        self.segments
                            .insert(index, MessageSegment::Text { text: text.clone() });
                    }
                }
                self.open.entry(index).or_insert(OpenKind::Text);
                self.send(StreamEvent::TextDelta {
                    block: self.block(index),
                    text,
                });
            }
            ContentEvent::TextEnd { index, text } => {
                self.segments
                    .insert(index, MessageSegment::Text { text: text.clone() });
                self.open.remove(&index);
                self.send(StreamEvent::TextEnd {
                    block: self.block(index),
                    text,
                });
            }
            ContentEvent::ThinkingStart { index } => {
                self.segments.insert(
                    index,
                    MessageSegment::Thinking {
                        text: String::new(),
                    },
                );
                self.open.insert(index, OpenKind::Thinking);
                self.send(StreamEvent::ThinkingStart {
                    block: self.block(index),
                });
            }
            ContentEvent::ThinkingDelta { index, text } => {
                match self.segments.get_mut(&index) {
                    Some(MessageSegment::Thinking { text: t }) => t.push_str(&text),
                    _ => {
                        self.segments.insert(
                            index,
                            MessageSegment::Thinking { text: text.clone() },
                        );
                    }
                }
                self.open.entry(index).or_insert(OpenKind::Thinking);
                self.send(StreamEvent::ThinkingDelta {
                    block: self.block(index),
                    text,
                });
            }
            ContentEvent::ThinkingEnd { index, text } => {
                self.segments.insert(
                    index,
                    MessageSegment::Thinking { text: text.clone() },
                );
                self.open.remove(&index);
                self.send(StreamEvent::ThinkingEnd {
                    block: self.block(index),
                    text,
                });
            }
            ContentEvent::ToolCallStart { index, id, name } => {
                self.segments.insert(
                    index,
                    MessageSegment::Tool { id: id.clone() },
                );
                self.tools.insert(
                    index,
                    ToolAcc {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: String::new(),
                    },
                );
                self.open.insert(index, OpenKind::Tool);
                self.send(StreamEvent::ToolCallStart {
                    block: self.block(index),
                    id,
                    name,
                });
            }
            ContentEvent::ToolCallDelta { index, text } => {
                let acc = self.tools.entry(index).or_insert_with(|| ToolAcc {
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                });
                acc.arguments.push_str(&text);
                self.segments
                    .entry(index)
                    .or_insert_with(|| MessageSegment::Tool {
                        id: acc.id.clone(),
                    });
                self.open.entry(index).or_insert(OpenKind::Tool);
                self.send(StreamEvent::ToolCallDelta {
                    block: self.block(index),
                    text,
                });
            }
            ContentEvent::ToolCallEnd {
                index,
                id,
                name,
                arguments,
            } => {
                self.segments
                    .insert(index, MessageSegment::Tool { id: id.clone() });
                if let Some(acc) = self.tools.get_mut(&index) {
                    acc.id = id.clone();
                    acc.name = name.clone();
                    acc.arguments = arguments.clone();
                }
                self.open.remove(&index);
                self.send(StreamEvent::ToolCallEnd {
                    block: self.block(index),
                    id,
                    name,
                    arguments,
                });
            }
        }
    }

    /// 当前已经用到的下一个全局块号。下一轮 provider 响应从这里接着编号。
    pub fn next_block(&self) -> usize {
        self.base
            + self
                .segments
                .keys()
                .next_back()
                .map(|i| i + 1)
                .unwrap_or(0)
    }

    /// 收工：补开着的块的 `*End`，交出有序段落和下一个块号。
    pub fn finish(mut self) -> (Vec<MessageSegment>, usize) {
        let open: Vec<(usize, OpenKind)> = self
            .open
            .iter()
            .map(|(i, k)| (*i, *k))
            .collect();
        for (index, kind) in open {
            match kind {
                OpenKind::Text => {
                    let text = match self.segments.get(&index) {
                        Some(MessageSegment::Text { text }) => text.clone(),
                        _ => String::new(),
                    };
                    self.open.remove(&index);
                    self.send(StreamEvent::TextEnd {
                        block: self.block(index),
                        text,
                    });
                }
                OpenKind::Thinking => {
                    let text = match self.segments.get(&index) {
                        Some(MessageSegment::Thinking { text }) => text.clone(),
                        _ => String::new(),
                    };
                    self.open.remove(&index);
                    self.send(StreamEvent::ThinkingEnd {
                        block: self.block(index),
                        text,
                    });
                }
                OpenKind::Tool => {
                    let id = self
                        .tools
                        .get(&index)
                        .map(|t| t.id.clone())
                        .filter(|s| !s.is_empty())
                        .or_else(|| match self.segments.get(&index) {
                            Some(MessageSegment::Tool { id }) => Some(id.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    let name = self
                        .tools
                        .get(&index)
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    let arguments = self
                        .tools
                        .get(&index)
                        .map(|t| t.arguments.clone())
                        .unwrap_or_default();
                    self.open.remove(&index);
                    self.segments
                        .insert(index, MessageSegment::Tool { id: id.clone() });
                    self.send(StreamEvent::ToolCallEnd {
                        block: self.block(index),
                        id,
                        name,
                        arguments,
                    });
                }
            }
        }
        let next = self.next_block();
        (self.segments.into_values().collect(), next)
    }
}
