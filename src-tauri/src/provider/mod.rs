//! 模型接入层：把「本地模型」和「云端模型」收敛成同一个流程。
//!
//! 设计要点是**协议靠探测、不靠用户选**：用户只需要输入链接地址并选择链接下的
//! 模型，剩下的（这是 Ollama 还是 OpenAI 兼容、底下有哪些模型）由这里自动问出来。
//!
//! 本地和云端走的是同一段代码，区别只有两个：云端要多带一个 `Authorization` 头，
//! 以及界面上的提示文案不同。所以这里用枚举分发而不是 trait 对象——两者行为一致，
//! 没必要为了抽象而抽象。

pub mod anthropic;
pub mod compat;
pub mod ollama;
pub mod openai;
pub mod responses;
mod shape;

use crate::domain::{
    ContentEvent, FinishReason, GenStats, ModelInfo, ProbeResult, Protocol, ThinkingBlock,
    ThinkingLevel,
};
use crate::error::{describe_http, fail, FailureKind, KivaiError, Result};
use crate::stream_segments::SegmentStream;
use serde_json::Value;
// 只有 `chat_stream`（测试入口）和模块内测试用得到频道；正式构建里全是段落入口。
#[cfg(test)]
use tauri::ipc::Channel;

/// 一次流式对话的结果。
///
/// 为什么要额外带一份 `text`：增量是直接通过 Channel 推给前端的，命令层在
/// `chat_stream` 返回之前看不到任何一个字。但消息要落库，落库就需要完整文本。
/// 所以让 provider 边推边累计，最后把完整文本一并交回。
pub struct ChatOutcome {
    /// 正式回答（要落库、要进下一轮上下文的那份）
    pub text: String,
    /// 这一轮响应里**出现过**的思考块，要跟着 assistant 消息原样回传。
    ///
    /// - `None`：不是思考模式，请求里不出现该协议的思考字段；
    /// - `Some(vec![])`：思考模式但推理为空，回传时**必须带空串**（省略会 400）；
    /// - `Some(blocks)`：原样带回（Anthropic 的 `signature`/`redacted` 在里面）。
    ///
    /// 展示用的纯文本由 [`ChatOutcome::thinking_text`] 派生，不再单独存一份字符串。
    pub thinking: Option<Vec<ThinkingBlock>>,
    pub stats: GenStats,
    /// 服务商报告的停止原因（见 [`FinishReason`]）。
    ///
    /// 流式里它出现在最后一块；中间块给的是 `null`，所以这里记**最后一次非空**的
    /// 那一句。认不出来就是 `Unknown`，不拿「有正文」去推 `Stop`。
    pub finish: FinishReason,
    /// 服务商原始停止词，保留给排查/适配器使用。
    ///
    /// 目前上层只读规范化后的 `finish`；这个字段先留着，避免以后为了排查
    /// 再回头改一遍适配器。
    #[allow(dead_code)]
    pub finish_raw: Option<String>,
    /// 这一轮模型决定调用的工具。空 = 没调，也就是这一轮就是最终回答。
    ///
    /// `arguments` 是**原样的 JSON 文本**，没解析过——解析是 agent 循环的事，
    /// 而且解析失败要变成一条工具结果（不是整轮失败），见 `deep::agent`。
    pub tool_calls: Vec<crate::domain::ToolCall>,
}

impl ChatOutcome {
    /// 把思考块拼成展示/落库用的纯文本。没有思考就是空串。
    pub fn thinking_text(&self) -> String {
        self.thinking
            .as_ref()
            .map(|blocks| blocks.iter().map(|b| b.text.as_str()).collect())
            .unwrap_or_default()
    }
}

/// 把流式返回的碎片拼成完整的工具调用。
///
/// ## 为什么单独一个东西、而不是在读取循环里就地拼
/// 因为这件事的形状**比它看起来复杂**，而且错了以后特别难查：
///
/// - **归并键只能是 `index`。** `name` 只在第一个碎片里出现，后面那些碎片靠 name
///   是认不出自己属于哪一次的；拿 name 当键的结果是名字丢了、或者参数挂到了别人身上。
/// - **`arguments` 会在一个 JSON 的中间断开。** 只能拼接，**绝不能边收边 parse**——
///   中途 parse 必然失败，而失败的样子是「参数永远是 `{}`」或者「偶尔解析失败」，
///   偶发性 bug，最难查。所以这里从头到尾只做字符串拼接，`finish()` 交出去的也是
///   原样文本。
/// - **三种形状都会遇到**：正常的 `index: 0,1,2`；`index` 从 1 开始；以及**压根没有
///   `index`**。最后一种靠下面 `push_delta` 里那条兜底规则处理。
/// - **有的实现一次性给全**（DeepSeek 实测如此），有的老老实实分片。两种都要能收。
///
/// 单独抽出来的另一个好处是能离线测：上面四种形状各自对应一条测试，不需要连模型。
#[derive(Default)]
pub struct ToolCallAccumulator {
    /// 用 `BTreeMap` 而不是 `Vec`：键是模型给的 `index`，而它**可能从 1 开始**。
    /// 用 Vec 就得自己补空位，一步没补对后面全错位。BTreeMap 还顺带保证了顺序
    /// （按 index 升序），正是模型给出调用的顺序。
    slots: std::collections::BTreeMap<u64, Slot>,
}

/// 喂进一个碎片之后，provider 需要知道的那几件事。
///
/// 只给事件层用：槽位号用来把同一个工具调用的碎片归到一起，`id`/`name` 是
/// 当前累计值（`ToolCallStart` 要带上），`arguments` 是**这一片**原文。
pub struct ToolCallChunk {
    pub index: u64,
    pub id: String,
    pub name: String,
    pub arguments: Option<String>,
}

#[derive(Default)]
struct Slot {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 有没有收到**能用的**调用。
    ///
    /// 判据要和 [`finish`](Self::finish) 一致（同样要求 name 非空），因为两个调用方
    /// 都是在问同一件事：「模型这一轮到底有没有要求调工具」。只按槽位数量判的话，
    /// 一个只带了 `id` 的空碎片会让「它调工具了」成立，而下面 `finish()` 又什么都没给，
    /// 于是 agent 循环收不到调用、正文又是空的——这一轮就凭空消失了。
    pub fn is_empty(&self) -> bool {
        self.slots.values().all(|s| s.name.is_empty())
    }

    /// 喂一个流式碎片（OpenAI 系的形状）。
    ///
    /// `index` 为 `None` 时的兜底规则，按「这个碎片是开头还是接续」分两种：
    /// - **带 `name`** —— 这是一次**新的**调用，开一个新槽。
    /// - **不带 `name`** —— 这是上一条的**续片**，接在最后那个槽后面。
    ///
    /// 规则本身不重要，重要的是它**确定**：没有 index 的实现，碎片顺序就是唯一的
    /// 线索，任何「猜」都可能把参数拼到别人身上。
    #[cfg(test)]
    pub fn push_delta(
        &mut self,
        index: Option<u64>,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) {
        let _ = self.push_delta_tracked(index, id, name, arguments);
    }

    /// 和 `push_delta` 一样，但把「落到哪个槽、当前 id/name、这一片参数」
    /// 交回去，给内容事件层用。生产路径只走这个入口。
    pub fn push_delta_tracked(
        &mut self,
        index: Option<u64>,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) -> ToolCallChunk {
        let idx = match index {
            Some(i) => i,
            None if name.is_some() => self.next_free(),
            None => *self.slots.keys().next_back().unwrap_or(&0),
        };

        let slot = self.slots.entry(idx).or_default();
        if let Some(id) = id {
            // 首片给 id。个别实现每片都给同一个 id，后到的覆盖前到的也还是同一个值，
            // 无害；不去「只在空的时候写」是为了万一首片真没给、后面补上了也能收住。
            slot.id = id.to_string();
        }
        if let Some(n) = name {
            slot.name.push_str(n);
        }
        if let Some(a) = arguments {
            slot.arguments.push_str(a);
        }
        ToolCallChunk {
            index: idx,
            id: slot.id.clone(),
            name: slot.name.clone(),
            arguments: arguments.map(str::to_string),
        }
    }

    /// 直接收一整个调用（Ollama 走这条：它的 `tool_calls` 通常是一次给全的）。
    /// 返回落到的槽位号，事件层要用它给工具块编号。
    pub fn push_whole(&mut self, id: Option<&str>, name: &str, arguments: String) -> u64 {
        let idx = self.next_free();
        self.slots.insert(
            idx,
            Slot {
                id: id.unwrap_or_default().to_string(),
                name: name.to_string(),
                arguments,
            },
        );
        idx
    }

    /// 收工，交出模型给的调用。
    ///
    /// **会给缺 `id` 的补一个。** Ollama 压根不给 id，而下一轮请求要用它把工具结果
    /// 指回对应的调用（`tool_call_id`）——没有 id 那句话就指不出去。补出来的 id 只在
    /// 这一轮内部用，只要唯一就行。
    ///
    /// 顺带把 `arguments` 缺块的情况兜成 `{}`：两种情况（模型没给参数、参数是空对象）
    /// 对工具来说是一回事，给个 `{}` 比给空串好，空串会变成一次「解析失败」的噪声。
    pub fn finish(self) -> Vec<crate::domain::ToolCall> {
        self.finish_with_index()
            .into_iter()
            .map(|(_, call)| call)
            .collect()
    }

    /// [`finish`](Self::finish) 的带槽位版本：内容事件层要靠槽位号找到对应的
    /// `ToolCallStart`，把最终的 id/完整参数补进 `ToolCallEnd`。
    pub fn finish_with_index(self) -> Vec<(u64, crate::domain::ToolCall)> {
        self.slots
            .into_iter()
            .filter(|(_, s)| !s.name.is_empty())
            .map(|(idx, s)| {
                (
                    idx,
                    crate::domain::ToolCall {
                        id: if s.id.is_empty() {
                            format!("call_{idx}")
                        } else {
                            s.id
                        },
                        name: s.name,
                        arguments: if s.arguments.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            s.arguments
                        },
                    },
                )
            })
            .collect()
    }

    /// 下一个还没被占用的 index。从 0 起找，不从 `len()` 推——键可能是 1、2、3。
    fn next_free(&self) -> u64 {
        (0u64..)
            .find(|i| !self.slots.contains_key(i))
            .unwrap_or_default()
    }
}

/// provider 内部的内容块编号器。
///
/// 它只做两件事：把连续的同类增量合成一个块，并在块结束时发出权威的 `*End`。
/// 块序号是**这一次响应内部**的 0、1、2……；跨轮次的全局偏移由调用方的
/// `SegmentStream` 加，provider 不关心。
#[derive(Default)]
pub struct BlockEmitter {
    next: usize,
    current: Option<CurrentBlock>,
}

enum CurrentBlock {
    Text { index: usize, text: String },
    Thinking { index: usize, text: String },
}

impl BlockEmitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&mut self, piece: &str, sink: &mut (dyn FnMut(ContentEvent) + Send)) {
        if let Some(CurrentBlock::Text { index, text }) = &mut self.current {
            text.push_str(piece);
            let index = *index;
            sink(ContentEvent::TextDelta {
                index,
                text: piece.to_string(),
            });
            return;
        }
        self.close(sink);
        let index = self.next;
        self.next += 1;
        sink(ContentEvent::TextStart { index });
        sink(ContentEvent::TextDelta {
            index,
            text: piece.to_string(),
        });
        self.current = Some(CurrentBlock::Text {
            index,
            text: piece.to_string(),
        });
    }

    pub fn thinking(&mut self, piece: &str, sink: &mut (dyn FnMut(ContentEvent) + Send)) {
        if let Some(CurrentBlock::Thinking { index, text }) = &mut self.current {
            text.push_str(piece);
            let index = *index;
            sink(ContentEvent::ThinkingDelta {
                index,
                text: piece.to_string(),
            });
            return;
        }
        self.close(sink);
        let index = self.next;
        self.next += 1;
        sink(ContentEvent::ThinkingStart { index });
        sink(ContentEvent::ThinkingDelta {
            index,
            text: piece.to_string(),
        });
        self.current = Some(CurrentBlock::Thinking {
            index,
            text: piece.to_string(),
        });
    }

    /// 给一个工具调用分配块号。会先结束当前正文/思考块——工具调用是模型
    /// 「说完了这一段、改去调工具」，顺序不能反。
    pub fn tool_block(&mut self, sink: &mut (dyn FnMut(ContentEvent) + Send)) -> usize {
        self.close(sink);
        let index = self.next;
        self.next += 1;
        index
    }

    /// 结束当前块。没有当前块时什么都不做，所以可以重复调用。
    pub fn close(&mut self, sink: &mut (dyn FnMut(ContentEvent) + Send)) {
        match self.current.take() {
            Some(CurrentBlock::Text { index, text }) => {
                sink(ContentEvent::TextEnd { index, text });
            }
            Some(CurrentBlock::Thinking { index, text }) => {
                sink(ContentEvent::ThinkingEnd { index, text });
            }
            None => {}
        }
    }

    /// 流收尾：把还开着的块补上权威 end。流中途断掉时调用方也会用
    /// `SegmentStream::finish` 兜底，这里是正常路径上的收口。
    pub fn finish(&mut self, sink: &mut (dyn FnMut(ContentEvent) + Send)) {
        self.close(sink);
    }
}

/// 把工具声明拼成两家都要的那个形状。
///
/// **两家要的是同一个形状**（都带 `type: "function"` 那层包装，见
/// <https://docs.ollama.com/api/chat> 和 OpenAI 的 tools 约定），所以放一处共用——
/// 分头写就会有一天改了一家忘了另一家，而症状是「只在这家模型上报错」。
///
/// 本来以为 Ollama 要的是裸的 `{name, description, parameters}`（`ToolSpec` 自己
/// 序列化出来的样子），实测那条测试直接打脸：它同样要包装。这就是为什么这里是
/// 一个独立函数，而不是让 `ToolSpec` 的 `Serialize` 顶上去。
pub fn tools_json(tools: &[crate::domain::ToolSpec]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    },
                })
            })
            .collect(),
    )
}

/// 探测/列模型时的超时。这类请求应当秒回，超过这个时间基本就是地址不对。
///
/// 正式流程不再探测地址（第三方清单走数据库、自定义按需列模型），只剩
/// `live_tests` 里的实测在用，所以跟着测试编。
#[cfg(test)]
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// 一次对话请求
pub struct ChatRequest<'a> {
    pub base_url: &'a str,
    pub api_key: Option<&'a str>,
    pub model: &'a str,
    pub messages: &'a [crate::domain::ChatMessage],
    /// 这条会话的推理等级。
    ///
    /// 档位是 Kivai 的统一词汇，由适配器翻译成各协议自己的写法：Anthropic
    /// `thinking.budget_tokens` / `thinking.disabled`，Ollama `think` 布尔值或
    /// 等级字符串；OpenAI 兼容流式接口没有统一字段，目前不发（也不显示控件）。
    /// 协议表达不了的档位就省略字段、按它自己的默认走。
    pub thinking: ThinkingLevel,
    /// 可用的工具。`None` = 不带工具，请求体里连 `tools` 这个键都不出现——
    /// 基础对话走的就是这一支，**深度AI 的开关关着时和加这个字段之前逐字节一样**。
    pub tools: Option<&'a [crate::domain::ToolSpec]>,
    /// 这个接入点生效的上下文窗口。
    ///
    /// 只有 Ollama 原生协议会把它发成 `options.num_ctx`；OpenAI 兼容服务不接受
    /// 这个字段，窗口由服务端自己配置，这里传了也只用于 Kivai 自己的预算计算。
    pub context_window: Option<usize>,
    /// 输出上限。`None` = 各协议用自己的默认值（Anthropic 必须给，默认 8192）。
    /// 各适配器落成自己的字段：OpenAI 兼容 `max_tokens`、Responses
    /// `max_output_tokens`、Ollama `options.num_predict`。
    pub max_tokens: Option<u32>,
}

/// 从 `usage` 里按点分路径取第一个数字。
///
/// 路径来自服务商目录（或协议默认口径）。同一个值可能有多个别名（Qwen 的
/// `cache_creation_input_tokens` / `cache_write_tokens`），按顺序取第一个，
/// **不做加总**。路径形状在目录解析时已经校验，这里只按 `.get(段)` 逐层取。
pub(crate) fn usage_number(usage: &Value, paths: &[String]) -> Option<u64> {
    paths.iter().find_map(|path| {
        let mut current = usage;
        for seg in path.split('.') {
            current = current.get(seg)?;
        }
        current.as_u64()
    })
}

/// 把用户填的地址整理成「接入点根地址」：
/// 去掉结尾的斜杠（否则会拼出 `//api/tags`），并剥掉文档里常见的接口尾巴。
///
/// **剥尾巴这一步是踩出来的**：很多人（包括我自己）是从服务商文档里把整条接口地址
/// 复制过来的，比如 `https://api.deepseek.com/v1/chat/completions` 或
/// `https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions`。
/// 直接拿它当根地址，我们会拼出 `.../chat/completions/v1/models` 这种谁也不认识的
/// 路径，报出来还是个 404，用户只会觉得「地址明明是对的」。
///
/// 只剥这几个已知的尾巴，不做更激进的猜测——万一以后有服务的根地址真就叫 `/models`，
/// 那也只能认了，但「粘整条地址」这种情况普遍得多。
pub fn normalize_base(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    for tail in [
        "/v1/chat/completions",
        "/chat/completions",
        "/v1/responses",
        "/responses",
        "/v1/messages/count_tokens",
        "/v1/messages",
        "/messages",
        "/v1/models",
        "/models",
        "/api/chat",
        "/api/tags",
    ] {
        if let Some(head) = b.strip_suffix(tail) {
            return head.trim_end_matches('/').to_string();
        }
    }
    b.to_string()
}

/// 这个地址是不是指向本机。
///
/// 「本地模型」以前靠 `endpoints.kind == local` 判断；现在自定义服务商统一是
/// `custom`，地址才是事实。只在**运行期优化/提示**里用（本地模型跑联网分类不值
/// 得、云端语音必须填 Key），不参与协议选择。
pub fn is_local_base(base: &str) -> bool {
    let rest = base.split_once("://").map(|(_, r)| r).unwrap_or(base);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host.strip_prefix('[') {
        stripped.split(']').next().unwrap_or(stripped)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    matches!(host.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// 地址最后一段是不是版本号（`v1`、`v3`、`v4`……）。
///
/// 火山方舟的兼容根地址是 `https://ark.cn-beijing.volces.com/api/v3`——
/// 版本段叫 `/v3`，不是 `/v1`。只认 `/v1` 的话会拼出
/// `/api/v3/v1/models`，一个必然 404 的地址。主机名里带 `v2.example.com`
/// 这种不会被误判：最后一段必须恰好是 `v` + 纯数字。
fn ends_with_version(b: &str) -> bool {
    let last = b.rsplit('/').next().unwrap_or("");
    let Some(n) = last.strip_prefix('v') else {
        return false;
    };
    !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
}

/// 拼 `/v1/...` 路径。
///
/// 要处理用户已经把版本段写进去的情况——比如智谱、DeepSeek 的文档里给的地址
/// 有时带 `/v1` 有时不带，两种都得能用，否则我们会拼出 `/v1/v1/models`；
/// 火山方舟的 `/api/v3` 同理，见 [`ends_with_version`]。
pub(crate) fn v1_path(base: &str, tail: &str) -> String {
    let b = normalize_base(base);
    if ends_with_version(&b) {
        format!("{b}/{tail}")
    } else {
        format!("{b}/v1/{tail}")
    }
}

/// 从地址里猜一个显示名，比如 `http://127.0.0.1:11434` → `127.0.0.1:11434`
pub fn suggest_label(base: &str) -> String {
    let b = normalize_base(base);
    let without_scheme = b
        .strip_prefix("https://")
        .or_else(|| b.strip_prefix("http://"))
        .unwrap_or(&b);
    let host = without_scheme.split('/').next().unwrap_or(without_scheme);
    if host.is_empty() {
        b
    } else {
        host.to_string()
    }
}

/// 探测顺序。
///
/// 有 Anthropic 的明显线索（Key 是 `sk-ant-`，或地址里带 `anthropic`）时先试它；
/// 否则保持老顺序（Ollama → OpenAI），最后才试 Anthropic——这样普通地址不会
/// 因为多了一个 `x-api-key` 探测而变慢，也不会把 OpenAI 兼容服务误判成 Anthropic。
fn probe_order(base: &str, api_key: Option<&str>) -> Vec<Protocol> {
    let key = api_key.unwrap_or("").trim();
    let hints_anthropic = key.starts_with("sk-ant-") || base.to_ascii_lowercase().contains("anthropic");
    if hints_anthropic {
        vec![Protocol::Anthropic, Protocol::Ollama, Protocol::OpenAi]
    } else if !key.is_empty() {
        vec![Protocol::Ollama, Protocol::OpenAi, Protocol::Anthropic]
    } else {
        vec![Protocol::Ollama, Protocol::OpenAi]
    }
}

/// 探测一个地址：按 [`probe_order`] 依次试，第一个列得出模型的协议胜出。
///
/// Ollama 同时提供 `/api/tags` 和 `/v1/models`，先试原生的可以拿到模型体积等
/// 更多信息；真正的 OpenAI 兼容服务没有 `/api/tags`，会 404 后落到下一档。
/// 两种服务都不用用户自己去选。
pub async fn probe(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<ProbeResult> {
    let base = normalize_base(base_url);
    if base.is_empty() {
        return fail("请先填模型地址。");
    }
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return fail("地址要以 http:// 或 https:// 开头。");
    }

    let order = probe_order(&base, api_key);
    let mut anthropic_err = None;
    let mut primary_err = None;

    for protocol in order.iter().copied() {
        let result = match protocol {
            Protocol::Ollama => ollama::list_models(client, &base).await,
            Protocol::OpenAi => openai::list_models(client, &base, api_key).await,
            Protocol::Anthropic => anthropic::list_models(client, &base, api_key).await,
            // Responses 与 Chat Completions 共用 `/v1/models`；探测顺序里没有它，
            // 这里只是让穷举匹配成立。
            Protocol::OpenAiResponses => openai::list_models(client, &base, api_key).await,
        };
        match result {
            Ok(models) => {
                return Ok(ProbeResult {
                    protocol,
                    protocol_label: protocol.label().to_string(),
                    models,
                    suggested_label: suggest_label(&base),
                })
            }
            Err(e) => match protocol {
                Protocol::Anthropic => anthropic_err = Some(e),
                Protocol::OpenAi | Protocol::OpenAiResponses => primary_err = Some(e),
                Protocol::Ollama => {}
            },
        }
    }

    // Anthropic 被优先试时，它的错误最能说明问题；否则报 OpenAI 的主错误，
    // 有 Anthropic 的诊断就附在后面。
    if order.first() == Some(&Protocol::Anthropic) {
        if let Some(e) = anthropic_err {
            return Err(e);
        }
    }
    match (primary_err, anthropic_err) {
        (Some(e), Some(a)) => Err(KivaiError::Msg(format!("{e}（Anthropic：{a}）"))),
        (Some(e), None) => Err(e),
        (None, Some(e)) => Err(e),
        (None, None) => fail("这个地址没有可用的模型接口。"),
    }
}

/// 按协议列模型
pub async fn list_models(
    client: &reqwest::Client,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<ModelInfo>> {
    match protocol {
        Protocol::Ollama => ollama::list_models(client, base_url).await,
        Protocol::OpenAi => openai::list_models(client, base_url, api_key).await,
        Protocol::Anthropic => anthropic::list_models(client, base_url, api_key).await,
        // 模型列表形状和 Bearer 鉴权与 Chat Completions 完全一致，直接复用。
        Protocol::OpenAiResponses => openai::list_models(client, base_url, api_key).await,
    }
}

/// 按协议流式对话，把规范化内容事件交给 `stream`。
///
/// provider 只产 [`ContentEvent`]，不碰 UI Channel：`stream` 负责收集有序段落、
/// 加全局块号、再转成 `StreamEvent` 发给界面。这样流中途失败时，调用方仍然
/// 拿着已经收到的段落（见 [`StreamEvent`] 上方那段说明）。
pub async fn chat_stream_collect(
    client: &reqwest::Client,
    protocol: Protocol,
    req: ChatRequest<'_>,
    stream: &mut SegmentStream<'_>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<ChatOutcome> {
    // 先拿提示通道再借 `stream`：提示直接走 `StreamEvent::Status`，不需要段落
    // 收集器的可变借用，适配器可以在握手阶段（还没吐任何内容时）告诉用户
    // 「正在用兼容形状重试」。
    let mut notice = stream.status_notifier();
    let mut sink = |ev: ContentEvent| stream.push(ev);
    match protocol {
        Protocol::Ollama => ollama::chat_stream(client, req, &mut sink, &mut notice, cancel).await,
        Protocol::OpenAi => openai::chat_stream(client, req, &mut sink, &mut notice, cancel).await,
        Protocol::Anthropic => anthropic::chat_stream(client, req, &mut sink, &mut notice, cancel).await,
        Protocol::OpenAiResponses => {
            responses::chat_stream(client, req, &mut sink, &mut notice, cancel).await
        }
    }
}

/// [`chat_stream_collect`] 的不要段落版本，只给测试用。
///
/// 内部仍然走同一套规范化事件，只是段落收完就丢掉；UI 事件照常通过 `tx` 发出。
/// 生产路径已经全部改走 `chat_stream_collect`（agent 需要拿到有序段落），所以
/// 这个入口不编进正式构建，只在 `cfg(test)` 下存在。
#[cfg(test)]
pub async fn chat_stream(
    client: &reqwest::Client,
    protocol: Protocol,
    req: ChatRequest<'_>,
    tx: &Channel<crate::domain::StreamEvent>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<ChatOutcome> {
    let mut stream = SegmentStream::new(0, tx);
    let result = chat_stream_collect(client, protocol, req, &mut stream, cancel).await;
    // 流中途失败也要把开着的块补上 end，界面上那半截内容不会缺一个收口。
    let _ = stream.finish();
    result
}

/// 非流式补全的额外选项。默认全关——老调用方（记忆整理、做梦）的行为一个字不变。
#[derive(Clone, Copy, Default)]
pub struct CompleteOptions {
    /// 能关就把思考关掉。分类、提炼这类后台小调用不需要（也不该）先想一分钟；
    /// 关不掉的服务商就照旧走默认，这里不猜。
    pub think_off: bool,
    /// 输出上限；`None` = 不塞这个字段（交给服务商默认）。
    pub max_tokens: Option<u32>,
    /// 上下文窗口。Ollama 原生协议发成 `options.num_ctx`，其余协议忽略。
    pub context_window: Option<usize>,
}

/// 一次非流式补全的结果：正文 + 停止原因。
///
/// 只有需要判断「是不是被输出上限截断」的调用方要这个（目前是会话压缩：
/// 半截摘要会把「未完成」那一行弄丢，不能落库）。其余后台调用只要正文，
/// 继续用 [`complete_with`]。
pub struct CompleteOutcome {
    pub text: String,
    pub finish: crate::domain::FinishReason,
}

/// 按协议做一次非流式补全（后台任务用）。
///
/// 能关思考、限输出、跟着这一轮的取消令牌一起停。联网的分类/提炼走这条：用户按
/// Esc 之后，后台还在等一个没人要的补全结果是最不该发生的事。
#[allow(clippy::too_many_arguments)]
pub async fn complete_checked(
    client: &reqwest::Client,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    messages: &[crate::domain::ChatMessage],
    opts: CompleteOptions,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<CompleteOutcome> {
    let fut = async {
        match protocol {
            Protocol::Ollama => {
                ollama::complete_checked(client, base_url, model, messages, opts).await
            }
            Protocol::OpenAi => {
                openai::complete_checked(client, base_url, api_key, model, messages, opts).await
            }
            Protocol::Anthropic => {
                anthropic::complete_checked(client, base_url, api_key, model, messages, opts).await
            }
            Protocol::OpenAiResponses => {
                responses::complete_checked(client, base_url, api_key, model, messages, opts).await
            }
        }
    };
    match cancel {
        Some(c) => tokio::select! {
            _ = c.cancelled() => fail("已中断。"),
            r = fut => r,
        },
        None => fut.await,
    }
}

/// [`complete_checked`] 的只要正文版本。行为和老接口逐字一致。
#[allow(clippy::too_many_arguments)]
pub async fn complete_with(
    client: &reqwest::Client,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    messages: &[crate::domain::ChatMessage],
    opts: CompleteOptions,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<String> {
    Ok(complete_checked(client, protocol, base_url, api_key, model, messages, opts, cancel)
        .await?
        .text)
}

/// 按协议做一次批量 embedding。
pub async fn embed(
    client: &reqwest::Client,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    match protocol {
        Protocol::Ollama => ollama::embed(client, base_url, model, inputs).await,
        Protocol::OpenAi => openai::embed(client, base_url, api_key, model, inputs).await,
        Protocol::Anthropic => fail("Anthropic Messages 协议没有 embedding 接口。"),
        Protocol::OpenAiResponses => fail("OpenAI Responses 协议没有 embedding 接口。"),
    }
}

/// 探测 embedding 接入点：先当 Ollama（`/api/embed`），再当 OpenAI 兼容
/// （`/v1/embeddings`）。返回 `(协议, 维度)`。
///
/// 顺序和聊天接入点的 [`probe`] 一致，理由也一样：Ollama 两种接口都可能有，
/// 先试原生能拿到它自己的模型；真正的云端服务没有 `/api/embed`，会落到第二条。
///
/// 这里必须**真的算一条向量**，不能只列模型：embedding 的模型名和对话模型是
/// 两套，`/v1/models` 里列出来的不代表能当 embedding 用。算一次也顺便把维度
/// 探出来——向量维度写错，余弦距离会整片算错，而且报错很难看懂。
pub async fn probe_embedding(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
) -> Result<(Protocol, u32)> {
    let base = normalize_base(base_url);
    if base.is_empty() {
        return fail("请先填 embedding 地址。");
    }
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return fail("地址要以 http:// 或 https:// 开头。");
    }
    if model.trim().is_empty() {
        return fail("请填 embedding 模型名。");
    }
    if base.to_ascii_lowercase().contains("anthropic") {
        return fail("Anthropic Messages 协议没有 embedding 接口，请换 Ollama 或 OpenAI 兼容的 embedding 服务。");
    }
    let probe = vec!["Kivai embedding probe".to_string()];

    let ollama_err = match ollama::embed(client, &base, model.trim(), &probe).await {
        Ok(mut v) if !v.is_empty() && !v[0].is_empty() => {
            return Ok((Protocol::Ollama, v.remove(0).len() as u32));
        }
        Ok(_) => "Ollama 返回了空向量。".to_string(),
        Err(e) => e.to_string(),
    };

    match openai::embed(client, &base, api_key, model.trim(), &probe).await {
        Ok(mut v) if !v.is_empty() && !v[0].is_empty() => {
            return Ok((Protocol::OpenAi, v.remove(0).len() as u32));
        }
        Ok(_) => {
            return fail(format!(
                "这个地址没有返回可用的 embedding 向量。Ollama：{ollama_err}；OpenAI 兼容：返回空向量。"
            ))
        }
        Err(e) => {
            return fail(format!(
                "这个地址没有可用的 embedding 接口。Ollama：{ollama_err}；OpenAI 兼容：{e}"
            ))
        }
    }
}

/// 构造一个探测专用（短超时）的 client。只剩 `live_tests` 在用。
#[cfg(test)]
pub fn probe_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .build()
        .unwrap_or_default()
}

/// 构造生成用的 client —— **不能设整体超时**。
///
/// `reqwest` 的 `.timeout()` 管的是整个请求，**包含读 body 的全过程**，不是「首字节超时」。
/// 本地 4B 模型在 CPU 上跑 20 tok/s，一段几百字的回答轻松超过一分钟；一旦设了整体超时，
/// 流会在半路被掐断，报出来的是「解码响应体失败」这种完全看不出原因的错。
/// 所以这里只限连接阶段，body 读多久都行——要不要停由取消令牌说了算。
///
/// 放在这里而不是 `AppState` 里，是为了让测试用上**和应用完全一样**的 client，
/// 否则测试验证的是另一套配置。
pub fn chat_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        // 服务商前面的网关通常 60 秒左右就回收空闲长连接，而 reqwest 默认留 90 秒
        // ——中间那半分钟里复用到的是一条**对方已经关掉**的连接。留得比网关短，
        // 宁可多握一次手，也别拿死连接去发 POST。
        .pool_idle_timeout(std::time::Duration::from_secs(25))
        .build()
        .unwrap_or_default()
}

/// 一次请求最多试几次（含第一次）。
const SEND_ATTEMPTS: u32 = 3;

/// 服务端/网关自己的临时故障：请求没被正常处理，重发通常就好。
///
/// `500` 也收进来：各家在过载、上游超时时常用它（Cloudflare/Anthropic 还有 529）。
/// 请求形状不对是 400，Key/余额是 401/402，限流是 429——那几个重试没用，不在这里。
fn retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 500 | 502 | 503 | 504 | 529)
}

/// 发送阶段出了错，能不能重来。
///
/// - `is_connect`：DNS / TCP / TLS 没建成；
/// - `is_timeout`：连接阶段超时（[`chat_client`] 只设了 connect_timeout）；
/// - `is_request`：请求没发出去就被对端关掉。**服务商回收空闲长连接之后，
///   复用那条死连接报的就是这一种**——它不是 `is_connect`，但正是用户看到的
///   「停一会儿再发第一句失败、重发就好」。
///
/// 已经有 HTTP 状态码的失败不在这里重试：那是服务商给的回答（Key、余额、限流、
/// 模型名），重试多少次都一样。
fn retryable_error(e: &reqwest::Error) -> bool {
    if e.status().is_some() {
        return false;
    }
    e.is_connect() || e.is_timeout() || e.is_request()
}

/// 429 的等待上限：单次 ≤10 秒、累计 ≤15 秒。超过就交回上层报错，而不是让
/// 用户对着转圈等半分钟。服务商给了 `Retry-After` 就按它等，没给就等 2 秒。
const RETRY_AFTER_MAX_MS: u64 = 10_000;
const RATE_LIMIT_TOTAL_MS: u64 = 15_000;
const RATE_LIMIT_DEFAULT_MS: u64 = 2_000;

/// 读 `Retry-After` 头，换算成毫秒。
///
/// 两种形状都允许（RFC 9110）：秒数，或者 HTTP 日期。日期形式要减当前时间，
/// 已经过去的值按 0 算。
pub fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs.saturating_mul(1000));
    }
    let at = chrono::DateTime::parse_from_rfc2822(raw).ok()?;
    let ms = at.timestamp_millis() - chrono::Utc::now().timestamp_millis();
    Some(ms.max(0) as u64)
}

/// 发请求，**拿到响应头之前**的偶发失败自动重来。
///
/// 只包住这一段是刻意的：这时一个字都还没送到界面上，重来不会重复输出。中段
/// 断流不在这里重试——那时用户已经看到半截内容，再发一次会把两段接在一起；
/// 那种情况由调用方报错，用户自己决定要不要重发。
///
/// 429 单独一档：它说明请求本身没问题，只是被限流了，等一会儿重发是对的；但如果
/// 响应体说的是**额度用尽**，再等也不会成功，直接交回上层。所以这里要把 429 的
/// 响应体读出来分类——这也是这个函数唯一会消费响应体的地方。
pub async fn send_with_retry<F>(build: F, what: &str, url: &str) -> Result<reqwest::Response>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut rate_limited_ms = 0u64;
    for attempt in 1..=SEND_ATTEMPTS {
        let last = attempt == SEND_ATTEMPTS;
        match build().send().await {
            Ok(resp) if resp.status().as_u16() == 429 => {
                let retry_after = retry_after_ms(resp.headers());
                let body = resp.text().await.unwrap_or_default();
                let err = http_failure(what, url, 429, &body, retry_after);
                // 额度用尽、或者认不出来的失败：不重试。
                if err.failure_kind() != FailureKind::RateLimited {
                    return Err(err);
                }
                let wait = retry_after
                    .unwrap_or(RATE_LIMIT_DEFAULT_MS)
                    .min(RETRY_AFTER_MAX_MS);
                if last || rate_limited_ms + wait > RATE_LIMIT_TOTAL_MS {
                    eprintln!(
                        "[provider] {what}：{url} 被限流，等待会超过总时限（{rate_limited_ms}ms），交给上层报错"
                    );
                    return Err(err);
                }
                rate_limited_ms += wait;
                eprintln!(
                    "[provider] {what}：{url} 被限流，{wait}ms 后重试（第 {attempt} 次）"
                );
                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                continue;
            }
            Ok(resp) if retryable_status(resp.status()) && !last => {
                eprintln!(
                    "[provider] {what}：{url} 返回 HTTP {}（第 {attempt} 次，准备重试）",
                    resp.status().as_u16()
                );
            }
            Ok(resp) => return Ok(resp),
            Err(e) if !last && retryable_error(&e) => {
                // 原始错误留在 stderr：界面那边只显示一句人话，排查得靠这一行。
                eprintln!("[provider] {what}失败（第 {attempt} 次，准备重试）：{e}");
            }
            Err(e) => return Err(http_err(e, what, url)),
        }
        // 重试间隔：300ms、600ms。够短，用户几乎察觉不到；也足够让网关把
        // 上一次的死连接彻底扔掉。
        tokio::time::sleep(std::time::Duration::from_millis(300 * u64::from(attempt))).await;
    }
    unreachable!("循环的最后一次一定会 return")
}

/// 针对几个「地址写法有坑」的服务商，给一句点对点的提示。
///
/// 起因是千问云：它的 OpenAI 兼容地址必须写成 `…/compatible-mode/v1`，只写域名
/// （像 DeepSeek 那样）会 404。这个坑对用户来说毫无线索——地址看着没毛病、
/// 报错也只有一句 404。而这两个服务商恰好是用户手上有 Key 的两个，值得专门说清楚。
fn vendor_hint(url: &str, status: u16) -> &'static str {
    let u = url.to_ascii_lowercase();
    if !u.contains("dashscope") {
        return "";
    }
    if status == 401 || status == 403 {
        return "千问云的 Key 分区域：北京用 dashscope.aliyuncs.com，\
                新加坡用 dashscope-intl.aliyuncs.com。走错域名会一直认证失败，\
                Key 本身没问题也会报这个错。";
    }
    // 只对 404 说路径：DashScope 的原生接口（语音识别/配音的
    // `multimodal-generation`）本来就不带 `/compatible-mode/`，在别的状态码上
    // 提醒用户补路径只会把排查方向带偏（用户实测 400 无效音色时就被这么误导过）。
    if status == 404 && !u.contains("/compatible-mode/") {
        return "千问云的 OpenAI 兼容地址必须带 /compatible-mode/v1 这一段，\
                整条应该是 https://dashscope.aliyuncs.com/compatible-mode/v1。\
                只写域名（DeepSeek 那种写法）在这边是 404。";
    }
    ""
}

/// 服务商说「这个模型不支持工具调用」时，各家用的说法。
///
/// 深度AI 目前最大的不确定项就是这个：`tools` 字段**没法事先问**，只能发一轮带工具的
/// 请求、看服务商说什么。而各家给的通常是一句没有上下文的 400，用户看到只会以为自己
/// 配置错了（地址？Key？模型名？），排查方向全是错的。
///
/// 这几条都是**实测或文档里抄下来的原话**，加一条要能说清是哪家说的：
///
/// - Ollama：`registry.ollama.ai/library/qwen3:4b does not support tools`
/// - OpenAI 系（含 Azure）：`Unrecognized request argument supplied: tools`
/// - 一部分兼容实现：`tools is not supported` / `does not support function calling`
///
/// ⚠️ **判据是字符串匹配，所以说到底只是「猜」**——但猜错的方向是安全的：猜中会多给
/// 一句提示、并把这个模型记进「不支持」名单（只活在这次运行的内存里），猜不中就是现在
/// 这个样子，什么都不变。**不要**拿它去做任何拦路的判断（比如「不支持就不发工具」），
/// 那样一次误判会让一个本来能用的模型永久用不了。
///
/// 也正因为是猜，它**没有**接进 [`http_failure`]：那个函数看不懂「这次请求带没带
/// `tools`」，基础对话踩到同一个 400 时会被凭空告知「你的模型不支持工具调用」——
/// 而这句话本身就是在把用户往错的方向指。调用它的是 `deep::commands`，那里知道
/// 这一轮到底发没发工具。
pub fn tools_unsupported(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "does not support tools",
        "does not support tool",
        "tools is not supported",
        "tool_calls is not supported",
        "does not support function calling",
        "unrecognized request argument supplied: tools",
        "unknown parameter: tools",
        "unsupported parameter: tools",
        "不支持工具",
    ];
    NEEDLES.iter().any(|n| m.contains(n))
}

/// 这一轮「没说完」时给用户的统一说明；正常停下的返回 `None`。
///
/// 两条路（工具循环和普通对话）共用同一句话：用户不该因为模型有没有工具
/// 而看到两种说法。
pub fn truncated_note(finish: FinishReason) -> Option<String> {
    truncated_note_for(finish, None)
}

/// 带这一次请求 usage 的版本：长度截断时，如果思考吃了输出的大头，把真实
/// 原因说出来。
///
/// 服务商把 reasoning 计入输出上限。实测 `agnes-3.0-flash` 一轮花掉 6 万多
/// token 想事情，正文刚开头就被 `length` 截断；这时原话「让它接着说完」会
/// 误导——再发一次它照样先把预算花在思考上（2026-12-04 连续两轮都是这样）。
/// 判据只看这一次请求的 usage：思考 ≥ 输出的一半就按「思考吃光预算」说。
/// 服务商不报 reasoning 或思考占比不高时，退回原话。
pub fn truncated_note_for(finish: FinishReason, stats: Option<&GenStats>) -> Option<String> {
    match finish {
        FinishReason::ContentFilter => {
            return Some(
                "服务商的内容审核拦下了这一轮输出，回答不完整。\
                 换一种说法再试，或者换一个模型。"
                    .to_string(),
            );
        }
        FinishReason::Length => {}
        _ => return None,
    }
    let (out, reasoning) = match stats.map(|s| (s.output_tokens, s.reasoning_tokens)) {
        Some((Some(out), Some(reasoning))) => (out, reasoning),
        _ => return Some(length_note()),
    };
    if out == 0 || reasoning == 0 || reasoning * 2 < out {
        return Some(length_note());
    }
    let pct = (reasoning * 100 / out).min(100);
    Some(format!(
        "输出上限主要被思考用掉了：这一轮 {out} 个输出 token 里约 {pct}%（{reasoning} 个）\
         是思考，正文没写完就被截断。把推理等级调低，或换一个思考更少的模型再试；\
         单纯让它「接着说完」多半还是会先把预算花光。"
    ))
}

fn length_note() -> String {
    "输出达到了服务商的长度上限，这一轮被截断了，回答不完整。\
     可以让它接着说完，或者换一个输出上限更大的模型。"
        .to_string()
}

/// 「上下文超出模型窗口」的判据。
///
/// 各家说法都不同，下面这些是实测或文档里抄下来的形状：OpenAI「maximum context
/// length」、Anthropic「prompt is too long」、千问「Range of input length」、
/// 硅基流动「Input length exceeds」、Ollama「exceeds the context length」。
/// 认不出来的就**不猜**——漏认的代价只是回到「一句看不懂的 400」，
/// 误认的代价是拿一次正常的 400 去做压缩重试。
pub fn is_context_overflow(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "context length",
        "context_length",
        "maximum context",
        "context window",
        "reduce the length of the messages",
        "prompt is too long",
        "input is too long",
        "input length exceeds",
        "too many tokens",
        "exceeds the maximum number of tokens",
        "上下文长度",
        "超出上下文",
        "上下文过长",
    ];
    NEEDLES.iter().any(|n| m.contains(n))
}

/// 余额/额度用尽。和「限流」共用 429，但**重试没有意义**，要分开。
pub fn looks_like_quota(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "insufficient_quota",
        "insufficient quota",
        "insufficient balance",
        "exceeded your current quota",
        "billing",
        "balance",
        "arrearage",
        "余额",
        "欠费",
        "额度不足",
    ];
    NEEDLES.iter().any(|n| m.contains(n))
}

/// 404 里「模型不存在」的说法。
///
/// 单独判这一个形状，是因为**大多数 404 是地址写错了**（少了 `/v1`、少了
/// `/compatible-mode`）。拿 404 一律当「模型不能聊天」既会把能力缓存记脏，
/// 又会让用户看不到「地址可能写错了」那句提示。
fn looks_like_model_missing(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    const EXPLICIT: &[&str] = &[
        "model_not_found",
        "invalid model",
        "unknown model",
        "not a valid model",
        "模型不存在",
        "模型未找到",
        "无效的模型",
    ];
    if EXPLICIT.iter().any(|n| m.contains(n)) {
        return true;
    }
    // OpenAI 系：「The model `gpt-x` does not exist」「model `x` not found」。
    // 要求同时出现 model 和后半句：否则网关的「404 Not Found」页面会被误认。
    m.contains("model")
        && (m.contains("not found") || m.contains("does not exist") || m.contains("no such"))
}

/// 400 里那些**不是**「模型不能聊天」的说法：Key、余额、限流、上下文、审核、
/// 思考模式的回传校验。
///
/// 判错的方向是不对称的：认宽了会把一个能用的模型锁进能力缓存（用户没有手动
/// 解除的入口），认窄了只是下一轮再撞一次 400，退回到今天的样子。
fn looks_like_config_or_content(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "api key",
        "apikey",
        "unauthorized",
        "authentication",
        "invalid token",
        "balance",
        "insufficient",
        "quota",
        "rate limit",
        "too many requests",
        "context length",
        "context_length",
        "maximum context",
        "too long",
        "content policy",
        "content_filter",
        "moderation",
        // 思考模式的回传校验（DeepSeek 等）。这是**请求形状**的问题，不是模型
        // 不能聊天；记进能力缓存会把它锁死——之后再怎么修代码都不发请求了。
        // 用户 2026-11-26 正是被这一条卡了一整晚（缓存里存的是修好之前的旧 400）。
        "reasoning_content",
        "reasoning content",
        // Responses 的专有字段同样属于请求形状：服务商不认 `reasoning.effort`、
        // `include`、加密推理内容或输出上限时，不能把模型锁进能力缓存。
        "reasoning effort",
        "reasoning.effort",
        "reasoning summary",
        "reasoning.summary",
        "'include'",
        "encrypted_content",
        "previous_response_id",
        "function_call_output",
        "max_output_tokens",
        "max output tokens",
        // 工具配对与思考块/签名：同样是请求形状问题。这里放宽是**兜底**——
        // 主判据是 `shape::hint`，它认得更细；两边都漏认时，代价只是回到
        // 「下一轮再撞一次 400」，而认宽了能避免把模型锁进能力缓存。
        "tool_calls",
        "tool_use",
        "tool_result",
        "thinking",
        "signature",
        // 输出上限是接入点/请求配置问题（例如给推理预算抬高了 max_tokens，
        // 但模型自己的输出上限更低）。不是「模型不能聊天」，不能进能力缓存。
        "max_tokens",
        "max tokens",
    ];
    NEEDLES.iter().any(|needle| m.contains(needle))
}

/// 「输出上限超过模型允许值」的 400/422，多半是推理预算把 `max_tokens`
/// 抬高了，而模型自己的输出上限更低（例如 Medium = 9216 > 8192）。
///
/// 只用来选提示文案：分类那边已经因为 needle 表里的 `max_tokens` 归成
/// `Other`，不会锁能力缓存。判宽了只是多说一句话，代价很小。
fn looks_like_output_limit(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    m.contains("max_tokens")
        || m.contains("max tokens")
        || m.contains("budget_tokens")
        || m.contains("budget tokens")
        || m.contains("max output")
        || m.contains("max_output_tokens")
        || m.contains("maximum allowed number of output")
}

/// 给一次非 2xx 响应分类。**只在这里判一次**，上层都读结论。
///
/// `text` 是响应体（服务商自己的原话优先，见 [`api_error`]）。
fn classify_failure(status: u16, text: &str) -> FailureKind {
    use FailureKind::*;
    if status == 402 {
        return QuotaExhausted;
    }
    if is_context_overflow(text) {
        return ContextOverflow;
    }
    if status == 429 {
        return if looks_like_quota(text) { QuotaExhausted } else { RateLimited };
    }
    if status == 401 || status == 403 {
        // 有的服务商（实测 Agnes 的视频接口）欠费时回 403，正文却写着
        // 「用户额度不足」。只按状态码判成 Auth 会把用户引去查 Key。
        return if looks_like_quota(text) {
            QuotaExhausted
        } else {
            Auth
        };
    }
    // 413 有些实现在「请求体太大」时用；和 400/422 同一档。
    //
    // 但「请求形状不对」不算模型不能聊天：工具配对、思考签名、推理回传这类
    // 400/422 会由适配层用兼容形状重试一次，**绝不能**进能力缓存——那会把
    // 一个本来能用的模型锁十分钟（用户没有手动解除的入口）。
    if matches!(status, 400 | 413 | 422)
        && !tools_unsupported(text)
        && !looks_like_config_or_content(text)
        && shape::hint(status, text).is_none()
    {
        return ModelUnavailable;
    }
    // 404 只有说清是「模型不存在」才算；地址写错也是 404，那种要留着
    // 「地址可能写错了」的提示。
    if status == 404 && looks_like_model_missing(text) {
        return ModelUnavailable;
    }
    Other
}

/// 流已经开始之后，服务商又把错误塞进 200 的流里送过来。
///
/// 这条路上没有状态码，只能看服务商原话。**只认能凭文字确定的几类**，
/// 其余一律 `Other`：认错会直接触发压缩重发或额度提示，比漏认代价大。
///
/// 目前只认上下文溢出、额度用尽、限流；`ModelUnavailable`/`Auth` 这类
/// 在流里几乎不会出现，不猜。
pub fn classify_stream_failure(text: &str) -> FailureKind {
    if is_context_overflow(text) {
        return FailureKind::ContextOverflow;
    }
    if looks_like_quota(text) {
        return FailureKind::QuotaExhausted;
    }
    if looks_like_rate_limit(text) {
        return FailureKind::RateLimited;
    }
    FailureKind::Other
}

fn looks_like_rate_limit(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    m.contains("rate limit") || m.contains("rate_limit") || m.contains("too many requests")
}

/// 把一段**不是模型说的**说明缀到回复末尾，前面加一条分隔线。
///
/// 用在两处，两侧的处境不同但形状一样：这一轮没有本机工具时那句指路
/// （`deep::off_reply`）、有工具但这一轮没走通时那三句交代
/// （`deep::commands::reply_note`）。
///
/// 抽成一个函数的理由只有一条：**分隔线是「这句不是模型说的」唯一的视觉判据**。
/// 两处各写一遍的话，早晚会出现「一处有分隔线、一处没有」，而用户看到的是
/// 「AI 有时候自己加一句莫名其妙的话」。
pub fn as_reply_note(hint: &str) -> String {
    format!("\n\n---\n\n{hint}")
}

/// 认出「不支持工具调用」之后追加给用户的那段话。
///
/// 只负责回答「所以我现在该干什么」；服务商自己的说法由**报错那条提示**带着
/// （深度AI 那条路上它是横幅，见 `deep::commands`）——所以这里说「在报错里」，
/// 不指方位：这段话现在活在**回复正文**里，它在屏幕上的位置和横幅不挨着。
/// 特意提一句本地模型：用户手上就有一个 qwen3.5-4b，而它恰好不支持——不点名的话，
/// 用户会觉得「我这不就是本地模型吗，怎么不行」。
pub const TOOLS_UNSUPPORTED_HINT: &str = "这个模型看起来**不支持工具调用**——服务商为这一轮的请求报了错\
     （原话在报错提示里，这一句只管你接下来该做什么）。\
     Kivai 的本机文件工具要靠它，换一个支持 function calling 的模型再试。\
     本地的 qwen3.5-4b 就不支持这一项，这是它的定位——它继续跑基础对话和记忆就够了。";

/// 模型把**工具调用写成了正文**——不是 API 级的函数调用，是它训练时那套 Qwen 模板。
///
/// 实测样本（硅基流动上的某个 Qwen。`tools` 字段确实发出去了，服务商也收了——那一轮的
/// `promptTokens` 里能看见工具声明的账——但它没有被翻译成 `tool_calls`，模型按模板
/// 自己把它吐进了正文）：
///
/// ```text
/// {{"name": "kivai_list_dir", "arguments": {"path": "C:\\Users\\…\\Kivai 测试目录"}}}
/// </tool_call>
/// ```
///
/// 看清楚这形状有多脏：`{` 多了一层、开头没有 `<tool_call>`、结尾倒多出一个 `</tool_call>`。
/// **所以判据不能是标签**（标签会缺、会变形、各家还不一样），只能是「我们自己的工具名
/// 落在 name 那一格里」——`kivai_` 前缀是这里最可靠的东西，正常对话里不会出现它。
///
/// ## 只认，**绝不解析**
///
/// 认出之后**不要**把这坨文本解析成一次真的调用然后执行。两个理由：
///
/// 1. 各家模板长得都不一样（`<tool_call>` / `<|tool_call|>` / `<function_call>` / 裸 JSON，
///    引号、转义、缺逗号，一个模型一个样）。解析代码会是个填不完的坑，而**填不满的那一半
///    是静默的**：用户只会觉得「它有时候能读文件，有时候不能」，查都没法查。
/// 2. 更要命的是安全：那条路**绕开了 `deep::policy` 那道白名单关卡**。参数是模型随手
///    写在正文里的文本，我们当真的去执行，等于给白名单开了一个后门。
///
/// 所以它唯一的用途是：**说明这个模型缺了一层东西**，然后请用户换一个。
///
/// 收 `tool_names` 而不是自己去问 `deep::registry`：依赖方向是单向的（`deep` 可以用
/// `provider`，反过来不行），provider 不该知道有哪些工具。
pub fn text_shaped_tool_call(text: &str, tool_names: &[&str]) -> Option<String> {
    let flat = squeeze(text);

    // 一、得点到我们某个工具的名字，而且是点**在 name 那一格上**的。
    let named = tool_names
        .iter()
        .map(|n| n.to_ascii_lowercase())
        .find(|n| has_name_value(&flat, n))?;

    // 二、还得有调用语句的另一半：参数那一格。
    //
    // 只有名字、没有参数格的，多半是在**解释**这套格式（或者用户问的就是「你有哪些工具」），
    // 不是在用它。误判的代价是不对称的：漏判只是回到今天的样子（模板当正文显示出来），
    // 误判会把这个模型关进「用不上工具调用」名单，而用户自己没法把它放出来。
    if !(flat.contains("arguments:")
        || flat.contains("arguments=")
        || flat.contains("parameters:")
        || flat.contains("parameters="))
    {
        return None;
    }

    Some(named)
}

/// 正文里有没有一个**带标签的工具调用模板**——这次不看工具名。
///
/// 只给「这一轮**根本没有本机工具**」的地方用（没有可用工作目录时的基础对话）。
/// 那里没有任何合法的调用，所以标签 + 参数格同时出现就只能是在演：名字是我们认识的、
/// 是历史里的 `ext__*`、还是它自己编的 `deepai_launch_program`，都不影响结论。
///
/// **深度AI 那条路不要用**：那边手里真有工具，模型解释格式时也可能写出同样的例子；
/// 那边按 [`text_shaped_tool_call`] 的名字判据认，已经够用。这里比它宽，正是因为
/// 「一个工具都没有」这个前提本身就已经排除了合法调用。
///
/// 返回值只用来给用户念一个名字；认不出名字时回「一个工具」，不影响这条判据。
pub fn tagged_tool_call(text: &str) -> Option<String> {
    let flat = squeeze(text);

    if !TEMPLATE_TAGS.iter().any(|tag| flat.contains(tag)) {
        return None;
    }

    // 和上面那条一样，要有参数那一格。只有标签、没有参数的，多半是在讲格式。
    if !(flat.contains("arguments:")
        || flat.contains("arguments=")
        || flat.contains("parameters:")
        || flat.contains("parameters="))
    {
        return None;
    }

    Some(called_name(&flat).unwrap_or_else(|| "一个工具".to_string()))
}

/// 从抹平后的模板里抠出 `name` 那一格的值，只为了给提示用。
///
/// 不追求解析正确：名字里出现逗号、括号就截断，太长的不要。提示里念错一个名字，
/// 代价远小于把这一段当成正常回答。
fn called_name(flat: &str) -> Option<String> {
    for key in ["name:", "name="] {
        let Some(at) = flat.find(key) else { continue };
        let rest = &flat[at + key.len()..];
        let end = rest
            .find(|c: char| matches!(c, ',' | '，' | '}' | '）' | ')' | ';' | ']'))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];
        let cut = candidate
            .find("arguments")
            .or_else(|| candidate.find("parameters"))
            .unwrap_or(candidate.len());
        let candidate = &candidate[..cut];
        if !candidate.is_empty() && candidate.chars().count() <= 64 {
            return Some(candidate.to_string());
        }
    }
    None
}

/// 模型把**工具结果**当正文写了出来——它这一轮一个工具都没调，却交了一份「结果」。
///
/// 实测原文（同一个会话，`tools_json` 为 NULL——这一轮**没有任何**真实调用，
/// 10-16 06:41:50 那条 `564526e8`）：
///
/// ````text
/// 好的，我来查看你的工作目录。
///
/// ```json
/// {
///   "result": {
///     "tool": "kivai_list_dir",
///     "status": "ok",
///     "output": [ {"name": "big.log", "size": "10.8 KB"}, …略… ]
///   }
/// }
/// ```
/// ````
///
/// 这不是「服务商没把 `tools` 翻译成 tool_calls」那一类（那种见上面那条）。证据是**形状不一样**：
/// 我们真实的工具结果长这样（`prompt::tool_result`）——
///
/// ```text
/// <result tool="kivai_list_dir" status="ok">
/// ```
///
/// 而它吐的是一份**自己改写成 JSON** 的版本。它应该是照着见过的真实结果仿的：同一条
/// 会话在 `05:33`–`06:09` 之间有六轮真的调用过（`messages.tools_json` 都有轨迹），
/// 那些 `<result tool=…>` 就在这条会话的上下文里。
///
/// 仿出来的东西**写错了**：那个目录里真有的文件名是 `报告-2026.txt`（68 B，现在还在盘上），
/// 它写的是 `report-2026.txt`（大小倒是对）——还把 `src-tauri/` 也一起列了进来，
/// 那个目录在那份列表里压根不存在。凭记忆重写 + 顺手编一点，这正是它最危险的地方：
/// **长得和真结果一模一样**，用户没有任何办法从界面上分辨。
///
/// ## 为什么和上面那条**分开报**，而不是复用同一句话
///
/// 那一条的证据是**服务商没把 `tools` 翻成 `tool_calls`**——那是能力/协议层的问题，
/// 所以「换一个支持 function calling 的模型」是对症的，也值得记进「用不上工具调用的
/// 模型」名单。
///
/// 这一条**推不出任何关于能力的事**：它这一轮只是没调（会调的模型也会偷懒、也会走神）。
/// 而记名单的代价是**不可逆的**——那个名单只活在内存里、用户在界面上删不掉，
/// 一个本来好用的模型会被白白关掉。所以调用方拿到的是一句「**这段别信**」，
/// 而不是一句「它不支持工具」，名单也一个字都不动。
///
/// ## 和上面那条一样：只认，**绝不执行**
///
/// 这里更没有可执行的东西——认出来的是一份**假输出**。唯一用途是告诉用户
/// 「这段不是硬盘给的」。
///
/// 判据必须同时有两半：`tool` 那一格（不是 `name`，模型复述结果时用的是 `tool`）
/// **和**结果那一半（`status` / `output`）。只有 `tool: kivai_x` 的句子多半是在解释
/// 工具列表或者在引用格式，不是伪造结果。误判的代价是给用户一句多余的提醒，
/// 但那句话本身是对的（这一轮确实没调工具），所以这里比 `text_shaped_tool_call` 宽松一点。
pub fn text_shaped_tool_result(text: &str, tool_names: &[&str]) -> Option<String> {
    let flat = squeeze(text);

    let named = tool_names
        .iter()
        .map(|n| n.to_ascii_lowercase())
        .find(|n| has_tool_value(&flat, n))?;

    if !(flat.contains("status:")
        || flat.contains("status=")
        || flat.contains("output:")
        || flat.contains("output="))
    {
        return None;
    }

    Some(named)
}

/// `flat` 里有没有「`name` 这一格 = `tool`」——`name:` 或 `name=` 后面正好跟着工具名。
///
/// 名字后面**不能紧跟着 `_`**：`kivai_list_dir_helper` 里也含着 `kivai_list_dir`，
/// 只按 `contains` 判的话，一个**不存在的**工具名会被报成它前缀上那个真工具，
/// 提示里就会写着一个它其实没打算调的名字。撞名的形状基本都是下划线连起来的长标识符，
/// 拦这一个字符就够了。
///
/// **只拦下划线、不拦字母**是权衡过的：标点抹平之后，「下一个键」会和名字粘在一起
/// （`name=kivai_openarguments=` 是正常形状），拦字母会把这种一起拦掉。
/// 而漏判的代价只是回到今天的样子（模板当正文显示出来），不值得为它多写一列判据。
fn has_name_value(flat: &str, tool: &str) -> bool {
    has_key_value(flat, &["name:", "name="], tool)
}

/// 同上，换了个格子名：模型复述工具**结果**时用的键是 `tool`，不是 `name`
/// （实测原文见 [`text_shaped_tool_result`]）。
///
/// `tool:` 不会误撞 `tools:` / `tool_call_id:`：needle 里带着那个冒号（或等号），
/// 键名后面必须**正好**是分隔符——`tools:` 在 `tool` 后面是 `s`，对不上。
fn has_tool_value(flat: &str, tool: &str) -> bool {
    has_key_value(flat, &["tool:", "tool="], tool)
}

/// 两个 `has_*_value` 的公共实现：`keys` 里任何一格的后面的值，正好是 `tool`。
fn has_key_value(flat: &str, keys: &[&str], tool: &str) -> bool {
    keys.iter().any(|key| {
        let needle = format!("{key}{tool}");
        // `at + needle.len()` 一定是字符边界：needle 全是 ASCII。
        flat.match_indices(&needle)
            .any(|(at, _)| !flat[at + needle.len()..].starts_with('_'))
    })
}

/// 模板残渣里那些「单独出现时不含任何信息」的符号。
///
/// 判据是「**这一行的全部内容**都在这张表里」——一行 `}` 或者 `</tool_call>` 是残渣，
/// 一行 `{"name": "kivai_list_dir"}` 不是（`name`、`kivai_list_dir` 这些字母活得下来）。
/// 所以这张表只需要收符号，不必去猜内容的形状。
const DEBRIS_TOKENS: &[&str] = &[
    "}", "]", "{", "[", ",", ":", "/", "|", "\\",
    "</tool_call>", "<tool_call>", "<|tool_call|>", "<|/tool_call|>",
    "</function_call>", "<function_call>",
];

/// 模板的标签。**只有**它出现在一行里，那一行才算「我们认得出这是模板」。
const TEMPLATE_TAGS: &[&str] = &[
    "</tool_call>", "<tool_call>", "<|tool_call|>", "<|/tool_call|>",
    "</function_call>", "<function_call>", "<|tool_calls_begin|>",
];

/// 把「只剩模板残渣的围栏块」从正文里清掉。
///
/// 实测原文（10-16 06:09:49 那条 `c79d6815`，这一轮**有**一次真实调用，所以它不属于
/// [`text_shaped_tool_call`] 那条路——那边只管「模型压根不会调工具」，这边管的是
/// 「它会调，但调用前后吐了一坨模板的尾巴」）：
///
/// ````text
/// 好的，我来查看你的工作目录。
///
/// ```json
/// }
/// </tool_call>
///
/// 这个目录 `C:\…\Kivai 测试目录` 里有以下文件和目录：
/// …（下面是一份正常的回答）
/// ````
///
/// 那个围栏里除了 `}` 和 `</tool_call>` 什么都没有，而且**它没有闭合**——串到正文结束
/// 都没等到收尾的 ` ``` `。两件事都很难看：块本身是纯噪音，更要命的是 markdown 会把
/// 围栏后面**整段正常回答**当成代码渲染成一个灰框（渲染器只认「开了没关」）。
///
/// ## 判据：必须见到模板标签，否则一个字都不动
///
/// 这和上面 [`text_shaped_tool_call`] 的取向**正好相反**，两边的理由也一样是对称的：
///
/// - 认「调用」**不能**靠标签：标签会缺、会变形（上面那段实测原文里开头就没有
///   `<tool_call>`、结尾倒多一个 `</tool_call>`），靠标签会把调用漏判成普通正文。
/// - 认「残渣」**必须**靠标签：这是我们唯一能断定「这坨东西是模板」的证据。
///   只按「一行里全是符号」判的话，```` ```json ```` 里放个 `{}` 讲空对象的正经代码块
///   会被一起吃掉。所以这里宁可漏——漏了只是留着一行 `}`，而误删是**用户的内容**。
///
/// 具体规则：围栏开头之后紧跟着的一串非空行如果**全是** [`DEBRIS_TOKENS`] 拼出来的，
/// 且其中至少有一行带 [`TEMPLATE_TAGS`]，就连同围栏开头一起吃掉；围栏正常闭合的
/// （残渣后面正好跟着收尾的 ` ``` `）把收尾那行也一起吃掉。碰到空行就停——空行是
/// 段落分隔，吃多了会把「我先看一下」和后面的回答粘成一坨。
///
/// 清理**只**用在这里（显示和回灌给模型的文本）。认模板调用用的是原文，
/// 免得将来这条规则放宽之后，把能认出来的形状先洗掉了。
pub fn strip_template_debris(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut i = 0;

    while i < lines.len() {
        let Some(marker) = fence_marker(lines[i]) else {
            out.push(lines[i]);
            i += 1;
            continue;
        };

        // 围栏开头后面紧跟着的那一串残渣行
        let mut j = i + 1;
        let mut saw_tag = false;
        while j < lines.len() && is_debris_line(lines[j]) {
            saw_tag |= has_template_tag(lines[j]);
            j += 1;
        }
        if !saw_tag {
            out.push(lines[i]);
            i += 1;
            continue;
        }

        // 残渣后面正好是收尾的那行 → 这是一个正常闭合的块，一起吃掉
        let mut end = j;
        if end < lines.len() && is_fence_closer(lines[end], marker) {
            end += 1;
        }
        // 前面是空行、后面也是空行 → 顺手吃掉一个，免得清完之后留下两个连续空行
        if out.last().is_some_and(|l| l.trim().is_empty())
            && end < lines.len()
            && lines[end].trim().is_empty()
        {
            end += 1;
        }
        i = end;
    }

    out.join("\n")
}

/// 这一行「有点东西，但东西全是符号」。
///
/// 空行**不算**：它是段落分隔，不是残渣（把它当残渣的话，上面那个循环会一路吃掉
/// 正文之间的空行，把回答粘成一大坨）。
fn is_debris_line(line: &str) -> bool {
    let mut rest = squeeze(line);
    if rest.is_empty() {
        return false;
    }
    for tok in DEBRIS_TOKENS {
        if rest.contains(tok) {
            rest = rest.replace(tok, "");
        }
    }
    rest.is_empty()
}

/// 这一行里有没有模板标签（标签在 [`DEBRIS_TOKENS`] 里，所以这种行必然是残渣行）。
fn has_template_tag(line: &str) -> bool {
    let s = squeeze(line);
    TEMPLATE_TAGS.iter().any(|t| s.contains(t))
}

/// 这一行是不是围栏的开头，是的话回它那串 marker（` ``` ` 或 `~~~`）。
fn fence_marker(line: &str) -> Option<&'static str> {
    let t = line.trim_start();
    if t.starts_with("```") {
        Some("```")
    } else if t.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

/// 这一行是不是这个围栏的收尾。
///
/// 判据是「**整行只有 marker 那一串字符**」：```` ```json ```` 这种带语言标记的只能算开头
/// （CommonMark 就是这么定的），```` ```` ```` 那种比开头长的可以收尾。
fn is_fence_closer(line: &str, marker: &str) -> bool {
    let t = line.trim();
    let Some(mark) = marker.chars().next() else {
        return false;
    };
    t.starts_with(marker) && t.chars().all(|c| c == mark)
}

/// 去掉所有引号、空白，把全角标点折成半角，再转小写。
///
/// 这样 `"name": "kivai_read_file"`、`'name':'kivai_read_file'`、`name = kivai_read_file`
/// 全都变成同一条 `name:kivai_read_file`。**模板的脏正是脏在标点上**（多一层大括号、
/// 引号里套反斜杠转义、中文引号），所以比对之前先把标点抹平，比写一串正则去迁就它靠谱，
/// 也省一个依赖。
fn squeeze(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        // 引号（半角、全角、中文）和空白一律不要
        if c.is_whitespace() || "\"'`“”「」『』".contains(c) {
            continue;
        }
        match c {
            // 全角冒号/等号折成半角：中文上下文里模型很爱用它们，
            // 「看起来只差一个冒号」比「不知道它为什么没认出来」好查得多。
            '：' => out.push(':'),
            '＝' => out.push('='),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// 认出「模型把工具调用写成了正文」之后给用户的那段话。
///
/// 和上面 [`TOOLS_UNSUPPORTED_HINT`] 的区别是**证据不一样**：那个是服务商自己说
/// 「不支持」（400），这个是我们要它干活、它把活儿写在了纸上。所以措辞留了余地
/// （「看起来」），但结论一样：换一个模型。
///
/// 落点是**回复正文**（`deep::commands` 把它缀在末尾，`as_reply_note`），这也是
/// 它唯一能活过重开的地方——而用户恰恰是重开之后才去设置里找那张名单的。
pub fn text_tools_unsupported_hint(tool: &str, excerpt: &str) -> String {
    format!(
        "这个模型**把工具调用写成了正文**，不是 API 级的函数调用——它想调「{tool}」，\
         但服务商没把它变成 `tool_calls`，于是那串模板原样流了出来。\n\
         看起来它没有可用的 function calling，Kivai 的本机文件工具用不上它\
         （已经记进「设置 → 通用设置 → 用不上工具调用的模型」那一行）。\
         换一个支持 function calling 的模型再问一次。\n\
         它写出来的原文：{excerpt}"
    )
}

/// 认出「模型把工具结果写成了正文」之后给用户的那段话。
///
/// 措辞的核心只有一件事：**别信上面那段**。它和真结果长得一模一样（同一个工具名、
/// 同样有 `status`、同样是一份文件列表），用户没有任何办法从界面上分辨——而实测那份
/// 里有个文件名是错的（`report-2026.txt`，盘上其实是 `报告-2026.txt`），
/// 用户要是照着它去 `kivai_read_file`，读的是一个不存在的文件。
///
/// 和 [`text_tools_unsupported_hint`] 的区别在**结论**：那一条要他换模型（服务商没把
/// `tools` 翻成 `tool_calls`，是能力/协议层的问题），这一条不要——这一轮它只是没调，
/// 从这上面推不出它会不会调，而那个名单用户在界面上删不掉（误伤进去就出不来了）。
///
/// 说到「重问一次」为止**不猜原因**：它可能是在复述前面某一轮的真结果（改动过一两个
/// 名字），也可能是直接编的——两种都不该当事实用，而用户也不需要先分清是哪一种。
///
/// 落点是**回复正文**（同 [`text_tools_unsupported_hint`]）：那段假清单就在正文里，
/// 点破它的话得挨着它，用户才有得对。
pub fn text_tool_result_hint(tool: &str, excerpt: &str) -> String {
    format!(
        "⚠️ 上面那段**不是工具给的**：这一轮它一个工具都没调（`tool_calls` 是空的），\
         却把一份看起来像结果的东西当正文写了出来——工具名「{tool}」、`status`、\
         文件列表，全都对得上，但硬盘这次没被读过。\n\
         所以那段里的文件名、大小、路径**一个字都别信**（实测那份就把一个真实存在的\
         文件名写错了）。重新问一次就行。\n\
         它写出来的原文：{excerpt}"
    )
}

/// **基础**那条路上认出「编了一份工具结果」之后给用户的那段话。
///
/// 和上面 [`text_tool_result_hint`] 是同一件事的两种处境，所以分成两条而不是共用：
///
/// - 深度那条路（上面那条）：工具是有的，它只是没调 → 「重新问一次就行」。
/// - 基础这条路（这一条）：**压根没有本机工具**——没有可用工作目录，模型连 `tools`
///   字段都没收到 → 重问一百次还是编的，出路只有把工作目录配好。
///
/// 认出来的判据完全一样（[`text_shaped_tool_result`]），只有拿到之后要说的话不同。
///
/// 2026-10-16 用户实测踩到的正是这一条：输入框上面那条提示条**出来了**（它管的是
/// 「这条消息像是在要求动电脑」），可回答照样是一份编的目录列表——那条提示管不了
/// 「模型照着历史里的残渣自己写一份」。
///
/// 不贴原文：这一段就在屏幕上（它就是那条回答），不像深度那条路要把残渣从整段正文里
/// 挑出来指给用户看。
pub fn text_tool_result_hint_without_tools(tool: &str) -> String {
    format!(
        "⚠️ 上面那段**是编的**：这一轮**没有任何本机工具可用**（没有可用的工作目录），\
         没有谁去读过硬盘，它却写出了一份看起来像工具返回的东西——工具名「{tool}」、\
         `status`、文件列表全都有。\n\
         所以那段里的文件名、大小、路径**一个字都别信**，重新问一次也是同样的结果。\
         要让它真的去看文件，去「设置 → 通用设置」指定一个工作目录\
         （这个会话如果挂在项目下，还要在「设置 → 深度设置」打开深度AI）。"
    )
}

/// **基础**那条路上认出「把工具调用写成了正文」之后给用户的那段话。
///
/// 和上面 [`text_tool_result_hint_without_tools`] 是一对：一个是编结果，一个是编调用。
/// 共同点是**这一轮根本没有本机工具**（没有可用的工作目录），所以重问一百次也不会
/// 执行；区别是这一段里没有假文件清单可提醒，只需要说清「调用没有发生、也不会有结果」。
///
/// 判据是 [`tagged_tool_call`]——它比深度那条路的判据宽（不看工具名），因为这里
/// 「一个工具都没有」已经把合法调用排除干净了。
pub fn text_tool_call_hint_without_tools(tool: &str) -> String {
    format!(
        "⚠️ 上面那段**没有执行**：这一轮**没有任何本机工具可用**（没有可用的工作目录），\
         它写出来的调用「{tool}」是模型自己编的——Kivai 没有收到这次调用，也不会有结果。\
         要让它真的动手，去「设置 → 通用设置」指定一个工作目录\
         （这个会话如果挂在项目下，还要在「设置 → 深度设置」打开深度AI）。"
    )
}

/// 把一次失败响应翻译成给用户看的一句话（两个入口共用，免得提示文案两处走样）。
///
/// 分类在这里算**一次**，结果挂在 `KivaiError::HttpStatus` 上；命令层和能力缓存
/// 直接读 `failure_kind()`，不再从这段人话里反解状态码。
fn http_failure(
    what: &str,
    url: &str,
    status: u16,
    body: &str,
    retry_after_ms: Option<u64>,
) -> KivaiError {
    let kind = classify_failure(status, body);
    let hint = match kind {
        FailureKind::ContextOverflow => {
            "这段对话已经超出模型能接收的长度。先用 /compress 压缩，\
             或者换一个上下文窗口更大的模型。"
        }
        FailureKind::QuotaExhausted => {
            // 最容易查错方向的一类：Key、地址、模型名全都是对的，就是账户里没钱。
            // 而且**探测能过、一对话才拦**——列模型接口在零余额下照样返回 200
            // （硅基流动实测如此），所以用户会以为配置没问题。
            "服务商说余额或额度不够，跟模型名、地址、Key 都没关系。\
             去服务商那边充值或领免费额度再试。\
             注意这类错误只在真正调用模型时才会出现，所以「探测通过」不代表能对话。"
        }
        FailureKind::RateLimited => {
            "请求太频繁。已经自动等过一轮，还是被挡回来；过一会儿再发。"
        }
        FailureKind::Auth => "多半是 API Key 不对，或者这个 Key 没有该模型的权限。",
        FailureKind::Other if status == 404 => "地址可能写错了，或者该服务不提供这个接口。",
        // 输出上限类 400：要给可操作的方向，否则用户只看到一句英文原话。
        // 放在形状分支前面——Anthropic 的「budget_tokens 与 max_tokens 不匹配」
        // 原话可能同时命中形状判据，但真正该做的是调接入点或降档。
        FailureKind::Other
            if matches!(status, 400 | 422) && looks_like_output_limit(body) =>
        {
            "服务商说这次请求的输出上限超过了模型允许的最大值。开启推理等级时，\
             Kivai 会把 max_tokens 抬到推理预算之上（Medium 9216、High 17408），\
             而模型自己的输出上限可能更低。在接入点设置里把「最大输出 tokens（max_tokens）」\
             设成模型支持的值（例如 8192，推理预算会自动夹在它下面），\
             或者把推理等级调低再试。"
        }
        // 形状 400/422：适配层已经按兼容形状试过一次（能修的才重试）。这里要说清
        // 不是模型不能用，否则用户会去换模型，而真正的问题是接入点/协议的形状。
        FailureKind::Other
            if matches!(status, 400 | 422) && shape::hint(status, body).is_some() =>
        {
            "服务商拒绝了这次请求的格式（工具调用配对、推理回传或思考签名）。\
             这是接入点和协议的兼容问题，不是模型不能聊天，也不会被记成「模型不可用」。\
             可以换一个原生协议接入点，或者换一个模型再试。"
        }
        _ => "",
    };
    let vendor = vendor_hint(url, status);
    // 服务商自己给的那句话通常比整段 JSON 有用（比如硅基流动那句
    // "Sorry, your account balance is insufficient"）。认得出来就只显示它，
    // 认不出来才退回去贴原文——原文里可能藏着我们没见过的说法，扔掉就没线索了。
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| api_error(&v))
        .unwrap_or_else(|| body.chars().take(300).collect());
    KivaiError::http_status(
        status,
        retry_after_ms,
        body,
        format!(
            "{what}失败：{url} 返回 HTTP {status}。{hint}{vendor}\n{}",
            detail.trim()
        ),
        kind,
    )
}

/// 从 reqwest 响应里读 JSON，顺带把 HTTP 状态错误翻译成人话。
pub async fn json_response(resp: reqwest::Response, url: &str, what: &str) -> Result<Value> {
    let status = resp.status();
    if !status.is_success() {
        let retry_after = retry_after_ms(resp.headers());
        let body = resp.text().await.unwrap_or_default();
        return Err(http_failure(what, url, status.as_u16(), &body, retry_after));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| KivaiError::Msg(format!("{what}失败：{url} 的返回不是合法 JSON（{e}）")))
}

/// 从返回的 JSON 里认出「这是一条错误」，并取出给人看的那句话。
///
/// 各家的错误形状不一样，这里都收一收：
///
/// - OpenAI 系 / DeepSeek / 千问：`{"error":{"message":"…"}}`
/// - Ollama：`{"error":"…"}`
/// - **硅基流动**：`{"code":30014,"message":"Token is invalid."}` —— 既没有 `error`
///   也没有标准的状态码语义。认不出这种形状的后果很具体：流读完了一个字都没有，
///   用户看到的是「发送成功但没有回答」，而真正的原因（额度不够、模型名不对）
///   就写在那个块里，被我们扔掉了。
///
/// 最后那条规则要求 `code` 和 `message` 同时出现、**且没有 `choices`**——正常的对话
/// 响应一定带 `choices`，加这道闸是为了不误伤任何正常块。
pub fn api_error(v: &Value) -> Option<String> {
    if let Some(m) = v["error"]["message"].as_str() {
        return Some(m.to_string());
    }
    if let Some(m) = v["error"].as_str() {
        return Some(m.to_string());
    }
    if v.get("choices").is_none()
        && v.get("code").is_some()
        && let Some(m) = v["message"].as_str()
    {
        return Some(m.to_string());
    }
    None
}

/// 底层请求出错时的统一包装
pub fn http_err(e: reqwest::Error, what: &str, url: &str) -> KivaiError {
    KivaiError::Msg(describe_http(&e, what, url))
}

/// 流式请求前的状态码检查：非 2xx 就直接把响应体里的错误读出来抛给用户。
///
/// 流式接口出错时，错误信息往往在 body 里而不是状态码里，所以这里要把 body 读出来，
/// 否则用户只会看到一句「400 Bad Request」而不知道为什么。
pub async fn ensure_success(
    resp: reqwest::Response,
    url: &str,
    what: &str,
) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let retry_after = retry_after_ms(resp.headers());
    let body = resp.text().await.unwrap_or_default();
    Err(http_failure(what, url, status.as_u16(), &body, retry_after))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用户把文档里整条接口地址粘进来时，尾部要能剥干净——
    /// 否则我们会拼出 `.../chat/completions/v1/models` 这种谁也不认识的路径。
    #[test]
    fn normalize_base_strips_pasted_endpoint_tails() {
        // (输入, 期望的根地址, 说明)
        let cases = [
            (
                "https://api.deepseek.com/v1/chat/completions",
                "https://api.deepseek.com",
                "DeepSeek 文档给的对话地址",
            ),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions",
                "https://dashscope.aliyuncs.com/compatible-mode",
                "千问云文档给的对话地址",
            ),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1/models",
                "https://dashscope.aliyuncs.com/compatible-mode",
                "千问云模型列表地址",
            ),
            (
                "http://127.0.0.1:11434/api/chat",
                "http://127.0.0.1:11434",
                "Ollama 的原生对话地址",
            ),
            (
                "http://127.0.0.1:11434/api/tags",
                "http://127.0.0.1:11434",
                "Ollama 模型列表",
            ),
            ("http://127.0.0.1:11434/", "http://127.0.0.1:11434", "多余的结尾斜杠"),
            ("  https://api.deepseek.com  ", "https://api.deepseek.com", "前后空格"),
            (
                "https://api.deepseek.com/v1",
                "https://api.deepseek.com/v1",
                "只到 /v1 就停下，别多剥",
            ),
            (
                "https://api.openai.com/v1/responses",
                "https://api.openai.com",
                "Responses 的完整对话地址",
            ),
            (
                "https://gateway.example/openai/v1/responses",
                "https://gateway.example/openai",
                "带路径前缀的 Responses 地址",
            ),
            (
                "https://gateway.example/responses",
                "https://gateway.example",
                "没有版本段的 Responses 地址",
            ),
            (
                "https://my-gateway.example.com/models",
                "https://my-gateway.example.com",
                "根地址后面只跟 /models 也要剥",
            ),
        ];

        for (input, want, why) in cases {
            assert_eq!(normalize_base(input), want, "「{why}」没处理对：{input}");
        }
    }

    /// Responses 的参数 400 是请求形状问题，不能把模型锁进能力缓存；真正的
    /// 「模型不能聊天」仍要能认出来。
    #[test]
    fn responses_param_errors_are_not_cached_as_model_unavailable() {
        use super::FailureKind;
        for text in [
            "Unsupported parameter: 'reasoning.effort' is not supported with this model.",
            "Unrecognized request argument supplied: encrypted_content",
            "Unknown parameter: 'include'.",
            "max_output_tokens must be greater than or equal to 16",
            "No tool output found for function call call_abc",
        ] {
            let kind = classify_failure(400, text);
            assert_ne!(kind, FailureKind::ModelUnavailable, "{text}: {kind:?}");
        }
        assert_eq!(
            classify_failure(400, "This model does not support chat completions."),
            FailureKind::ModelUnavailable
        );
    }

    /// 403 不一定是 Key 的问题：服务商欠费时也可能回 403，正文里写着额度不足。
    #[test]
    fn forbidden_with_quota_body_is_quota_not_auth() {
        use super::FailureKind;
        assert_eq!(
            classify_failure(403, "用户额度不足，剩余额度: ￥0.000000"),
            FailureKind::QuotaExhausted
        );
        assert_eq!(
            classify_failure(403, "{\"error\":\"insufficient balance\"}"),
            FailureKind::QuotaExhausted
        );
        // 真正的鉴权失败照旧。
        assert_eq!(
            classify_failure(401, "未提供令牌"),
            FailureKind::Auth
        );
    }

    /// 剥完之后拼出来的必须是真的能用的地址——这一步才是目的。
    #[test]
    fn pasted_ends_up_at_the_right_endpoint() {
        assert_eq!(
            v1_path("https://api.deepseek.com/v1/chat/completions", "models"),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            v1_path(
                "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions",
                "models"
            ),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/models"
        );
        // 只写域名的情况：拼出来是 /v1/models，千问那边是 404 —— 这正是 vendor_hint 要拦的
        assert_eq!(
            v1_path("https://dashscope.aliyuncs.com", "models"),
            "https://dashscope.aliyuncs.com/v1/models"
        );
        // 火山方舟：根地址的版本段是 /v3，不能再补一层 /v1
        assert_eq!(
            v1_path("https://ark.cn-beijing.volces.com/api/v3", "models"),
            "https://ark.cn-beijing.volces.com/api/v3/models"
        );
        assert_eq!(
            v1_path("https://ark.cn-beijing.volces.com/api/v3", "chat/completions"),
            "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
        );
        // 用户把方舟文档里的整条地址粘进来，也要落到同一个地方
        assert_eq!(
            v1_path("https://ark.cn-beijing.volces.com/api/v3/chat/completions", "models"),
            "https://ark.cn-beijing.volces.com/api/v3/models"
        );
    }

    /// 版本段只认「最后一段恰好是 v+数字」，别把主机名里带 v2 的误判成版本。
    #[test]
    fn version_suffix_does_not_catch_hostnames() {
        assert_eq!(
            v1_path("https://v2.example.com", "models"),
            "https://v2.example.com/v1/models"
        );
        assert_eq!(
            v1_path("https://example.com/api/v1beta", "models"),
            "https://example.com/api/v1beta/v1/models"
        );
    }

    /// 千问云那两个最坑的错误要能收到针对性提示，其它服务商不能被误伤。
    #[test]
    fn vendor_hint_only_fires_for_the_known_trap() {
        // 少了 /compatible-mode/v1 的千问地址 → 必须提示补上
        let h = vendor_hint("https://dashscope.aliyuncs.com/v1/models", 404);
        assert!(h.contains("/compatible-mode/v1"), "应该给出路径提示，实际：{h}");

        // 地址写对了但认证失败 → 该提示区域问题，而不是再喊一次加路径
        let h = vendor_hint("https://dashscope.aliyuncs.com/compatible-mode/v1/models", 401);
        assert!(h.contains("区域"), "应该给出区域提示，实际：{h}");

        // 地址写对、错误跟路径和认证都无关时不要乱说
        assert_eq!(
            vendor_hint("https://dashscope.aliyuncs.com/compatible-mode/v1/models", 429),
            ""
        );

        // DashScope 原生语音接口本来就不带 /compatible-mode/；400 是参数错误
        // （比如音色不对），不能再喊「补兼容路径」，否则排查方向全错。
        assert_eq!(
            vendor_hint(
                "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation",
                400
            ),
            ""
        );

        // 别的服务商一个字都不该多嘴
        assert_eq!(vendor_hint("https://api.deepseek.com/v1/models", 404), "");
        assert_eq!(vendor_hint("https://api.deepseek.com/v1/models", 401), "");
    }

    /// 各家错误体的形状都要能认出来。
    ///
    /// 硅基流动那条是**实测抄下来的原文**（不带 Key 请求 `/v1/models` 的真实返回）。
    /// 它的麻烦在于既没有 `error` 字段、HTTP 状态也可能是 200（错误夹在流里送来），
    /// 认不出来就变成「一个问题问下去，一个字都不回，也不报错」。
    #[test]
    fn api_error_recognizes_every_shape() {
        // 硅基流动：token 无效
        let sf: Value = serde_json::from_str(
            r#"{"code":30014,"data":null,"message":"Token is invalid."}"#,
        )
        .unwrap();
        assert_eq!(api_error(&sf).as_deref(), Some("Token is invalid."));

        // 同一家，另一种错误：模型名不存在
        let sf2: Value = serde_json::from_str(
            r#"{"code":20012,"data":null,"message":"Model does not exist. Please check it carefully."}"#,
        )
        .unwrap();
        assert!(api_error(&sf2).unwrap().contains("does not exist"));

        // OpenAI 系 / DeepSeek / 千问
        let oa: Value =
            serde_json::from_str(r#"{"error":{"message":"Incorrect API key provided"}}"#).unwrap();
        assert_eq!(api_error(&oa).as_deref(), Some("Incorrect API key provided"));

        // Ollama
        let ol: Value = serde_json::from_str(r#"{"error":"model not found"}"#).unwrap();
        assert_eq!(api_error(&ol).as_deref(), Some("model not found"));

        // 正常块不能被误判成错误 —— 这是加 choices 那道闸的意义
        let ok: Value = serde_json::from_str(
            r#"{"id":"1","choices":[{"delta":{"content":"你好"}}],"created":1,"code":"ok"}"#,
        )
        .unwrap();
        assert_eq!(api_error(&ok), None);
    }

    /// 402 零余额：话要说给人听，别把整段 JSON 摊到用户脸上。
    ///
    /// body 是 2026-10-15 实测抄下来的原文（拿真实 Key 打硅基流动，
    /// 用 `Qwen/Qwen2.5-7B-Instruct` 对话的返回）。这条错误的特殊之处在于
    /// **列模型接口是 200**，所以「探测通过」和「能不能对话」是两件事——
    /// 提示里必须把那句容易误导人的话说明白。
    #[test]
    fn http_failure_prefers_the_vendors_own_message() {
        let e = http_failure(
            "发起对话",
            "https://api.siliconflow.cn/v1/chat/completions",
            402,
            r#"{"code":30001,"message":"Sorry, your account balance is insufficient","data":null}"#,
            None,
        );
        let msg = e.to_string();
        assert!(msg.contains("402"), "状态码要留着，实际：{msg}");
        assert!(msg.contains("余额"), "402 得翻译成余额问题，实际：{msg}");
        assert!(
            msg.contains("insufficient"),
            "服务商原话要保留，那是它自己的说法，实际：{msg}"
        );
        assert!(
            !msg.contains("30001"),
            "认出 message 之后就不该再摊整段 JSON，实际：{msg}"
        );
    }

    /// 认不出「不支持工具调用」的代价很具体：用户看到一个 400，然后去查地址、
    /// 查 Key、查模型名——三样全是对的，错的是这个模型压根没有这个能力。
    ///
    /// 这条测的是**识别**，不管提示文案（文案在 `TOOLS_UNSUPPORTED_HINT` 里，
    /// 改措辞不该让测试红）。
    #[test]
    fn unsupported_tools_is_recognized_across_vendors() {
        // Ollama 实测形状（模型名 + does not support tools）
        assert!(tools_unsupported(
            "发起对话失败：http://127.0.0.1:11434/api/chat 返回 HTTP 400。\
             registry.ollama.ai/library/qwen3:4b does not support tools"
        ));
        // OpenAI 系
        assert!(tools_unsupported(
            "Unrecognized request argument supplied: tools"
        ));
        // 大小写不敏感
        assert!(tools_unsupported("Tools Is Not Supported"));
        // 中文服务商
        assert!(tools_unsupported("该模型不支持工具调用"));

        // 别的 400 不该被认成这个 —— 认错了会把用户往错的方向指
        assert!(!tools_unsupported("Invalid API key provided"));
        assert!(!tools_unsupported("Sorry, your account balance is insufficient"));
        assert!(!tools_unsupported("Model does not exist. Please check it carefully."));
        assert!(!tools_unsupported(""));
    }

    /// 「这个模型不能聊天」的判据要窄：宽了会把能用的模型锁进能力缓存
    /// （十分钟内没有手动解除入口），窄了只是下一轮再撞一次 400。
    ///
    /// 分类现在是 `http_failure` 算一次挂在错误上，命令层读 `failure_kind()`；
    /// 这里测的就是那个结论。
    #[test]
    fn only_a_refusal_of_the_model_itself_is_cached() {
        let fail = |status, body| {
            http_failure(
                "发起对话",
                "https://api.example.com/v1/chat/completions",
                status,
                body,
                None,
            )
        };

        // 图像模型当对话模型（用户报的那条）
        let image_model = fail(
            400,
            r#"{"error":{"message":"model agnes-image-2.1-flash does not support chat"}}"#,
        );
        assert_eq!(image_model.status(), Some(400));
        assert_eq!(image_model.failure_kind(), FailureKind::ModelUnavailable);

        // 模型不存在也是「聊不了」，可以记
        assert_eq!(
            fail(
                404,
                r#"{"error":{"message":"The model `agnes-image-2.1-flash` does not exist"}}"#
            )
            .failure_kind(),
            FailureKind::ModelUnavailable
        );
        // 但**地址写错的 404** 不能记：那种要留着「地址可能写错了」的提示。
        assert_eq!(fail(404, "{}").failure_kind(), FailureKind::Other);
        assert_eq!(
            fail(404, "<html><body>404 Not Found</body></html>").failure_kind(),
            FailureKind::Other
        );

        // 不支持工具调用：去掉工具就能聊，不能记
        assert_eq!(
            fail(400, r#"{"error":{"message":"does not support tools"}}"#).failure_kind(),
            FailureKind::Other
        );

        // Key / 余额 / 限流 / 上下文 / 审核 / 思考模式回传都不是模型能力问题
        for (status, body, want) in [
            (401, r#"{"error":{"message":"invalid api key"}}"#, FailureKind::Auth),
            (403, "{}", FailureKind::Auth),
            (402, r#"{"error":{"message":"insufficient balance"}}"#, FailureKind::QuotaExhausted),
            (429, r#"{"error":{"message":"rate limit exceeded"}}"#, FailureKind::RateLimited),
            (429, r#"{"error":{"message":"insufficient_quota"}}"#, FailureKind::QuotaExhausted),
            (400, r#"{"error":{"message":"maximum context length exceeded"}}"#, FailureKind::ContextOverflow),
            (400, r#"{"error":{"message":"This model's maximum context length is 8192 tokens."}}"#, FailureKind::ContextOverflow),
            (413, r#"{"error":{"message":"prompt is too long: 210000 tokens"}}"#, FailureKind::ContextOverflow),
            // 思考模式的回传校验：请求形状问题，改代码就能好，绝不能锁死模型。
            // 2026-11-26 用户就是被这一条挡了一整晚（缓存里是修复前的旧 400）。
            (
                400,
                r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API."}}"#,
                FailureKind::Other,
            ),
            // 工具配对 / 思考签名 / 422：同样是请求形状，适配层会用兼容形状重试一次。
            // 这类错误绝不能进能力缓存，否则一个能用的模型会被锁十分钟。
            (
                400,
                r#"{"error":{"message":"An assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'."}}"#,
                FailureKind::Other,
            ),
            (
                400,
                r#"{"error":{"message":"messages.1.content.0.thinking.signature: Field required"}}"#,
                FailureKind::Other,
            ),
            (
                422,
                r#"{"error":{"message":"An assistant message with 'tool_calls' must be followed by tool messages."}}"#,
                FailureKind::Other,
            ),
            // 输出上限是请求配置问题（推理预算抬高 max_tokens 撞到模型自己的
            // 上限时），不是模型不能聊天。
            (
                400,
                r#"{"error":{"message":"max_tokens: 17408 > 8192, which is the maximum allowed number of output tokens"}}"#,
                FailureKind::Other,
            ),
            (500, "{}", FailureKind::Other),
        ] {
            assert_eq!(
                fail(status, body).failure_kind(),
                want,
                "HTTP {status} 的分类不对：{body}"
            );
        }
    }

    /// 流内错误只有服务商原话，没有状态码；只认能确定的几类。
    #[test]
    fn classifies_errors_that_arrive_inside_a_200_stream() {
        for (text, want) in [
            (
                "maximum context length exceeded",
                FailureKind::ContextOverflow,
            ),
            ("prompt is too long: 210000 tokens", FailureKind::ContextOverflow),
            ("insufficient balance", FailureKind::QuotaExhausted),
            ("exceeded your current quota", FailureKind::QuotaExhausted),
            ("rate limit exceeded", FailureKind::RateLimited),
            ("too many requests", FailureKind::RateLimited),
            ("model is overloaded", FailureKind::Other),
            ("", FailureKind::Other),
        ] {
            assert_eq!(
                classify_stream_failure(text),
                want,
                "流内错误的分类不对：{text}"
            );
        }
        assert_eq!(
            KivaiError::stream("x", "").failure_kind(),
            FailureKind::Other
        );
        assert_eq!(
            KivaiError::stream_kind("x", "", FailureKind::ContextOverflow).failure_kind(),
            FailureKind::ContextOverflow
        );
    }

    // ─────────────────── 「工具调用写成了正文」 ───────────────────
    //
    // 这几条锁的是**判据的形状**，其中第一条是实测原文。模板本身就是脏的
    // （多一层大括号、缺开头标签、多结尾标签），所以判据必须钉在「我们自己的
    // 工具名落在 name 那一格」上，而不是钉在标签或 JSON 合法性上。

    const NAMES: &[&str] = &["kivai_list_dir", "kivai_read_file", "kivai_search_files", "kivai_open"];

    /// 实测原文，一个字没改（硅基流动的 Qwen 把这一整段当正文吐出来了）。
    #[test]
    fn the_real_world_sample_is_recognized() {
        let raw = r#"{{"name": "kivai_list_dir", "arguments": {"path": "C:\\Users\\demo\\AppData\\Local\\Temp\\Kivai 测试目录"}}}
</tool_call>"#;
        assert_eq!(
            text_shaped_tool_call(raw, NAMES).as_deref(),
            Some("kivai_list_dir")
        );
    }

    /// 标点怎么写都算：单引号、全角冒号、键值之间塞空格/换行。
    /// 模型不会老老实实吐标准 JSON，比对之前先把标点抹平就是为了这些。
    #[test]
    fn punctuation_variants_still_match() {
        for raw in [
            r#"{"name":"kivai_read_file","arguments":{"path":"a.txt"}}"#,
            "{'name': 'kivai_search_files', 'arguments': {'name': 'Cargo.toml'}}",
            "name = kivai_open\narguments = {\"path\": \"a.txt\"}",
            "{\"name\"：\"kivai_read_file\"，\"arguments\"：{}}",
        ] {
            assert!(
                text_shaped_tool_call(raw, NAMES).is_some(),
                "没认出来：{raw}"
            );
        }
    }

    /// 反过来，这些**不该**被认成工具调用。
    ///
    /// 误判的代价不对称：漏判只是回到今天的样子（模板当正文显示），误判会把这个模型
    /// 关进「用不上工具调用」名单，而用户自己没办法把它放出来。所以宁可漏。
    #[test]
    fn ordinary_prose_is_not_mistaken_for_a_tool_call() {
        // 正经回答（提都没提工具）
        assert!(text_shaped_tool_call("目录里有三个文件，要我读哪个？", NAMES).is_none());
        // 提了工具名，但是散文，没有 name 那一格
        assert!(
            text_shaped_tool_call("我可以用 kivai_read_file 去读它，arguments 是一个路径。", NAMES)
                .is_none()
        );
        // 有 name 那一格，但值的不是我们的工具（别的模型的模板 / 用户在问格式）
        assert!(
            text_shaped_tool_call(
                r#"比如写 {"name": "read_file", "arguments": {"path": "a.txt"}}"#,
                NAMES
            )
            .is_none()
        );
        // 名字对、但没有参数那一格：多半是在解释格式，不是在用它
        assert!(
            text_shaped_tool_call(r#"工具 kivai_list_dir 的 "name" 就长这样"#, NAMES).is_none()
        );
        // 前缀撞名：`kivai_list_dir_helper` 里也含着 `kivai_list_dir`，但它不是我们的工具。
        // 只按 contains 判的话这里会报出一个它压根没打算调的名字。
        assert!(
            text_shaped_tool_call(r#"{"name": "kivai_list_dir_helper", "arguments": {}}"#, NAMES)
                .is_none()
        );
        assert!(text_shaped_tool_call("", NAMES).is_none());
    }

    /// 名字是**参数**传进来的，不是写死在函数里的——依赖方向（`deep` 单向依赖
    /// `provider`）靠的就是这一点。
    #[test]
    fn tool_names_come_from_the_caller() {
        let raw = r#"{"name": "other_tool", "arguments": {}}"#;
        assert!(text_shaped_tool_call(raw, NAMES).is_none());
        assert_eq!(
            text_shaped_tool_call(raw, &["other_tool"]).as_deref(),
            Some("other_tool")
        );
    }

    // ─────────── 「关着的时候，任何带标签的调用都是编的」 ───────────
    //
    // 这一条**不看名字**：只有「这一轮一个工具都没有」这个前提，才轮得到它。
    // 实测样本是 2026-10-17 20:52 那条：模型照着前面的定义对话，把
    // `<tool_call>{"name":"where_is",…}` 当正文吐了出来。

    #[test]
    fn a_tagged_call_is_recognized_without_any_known_name() {
        let raw = r#"我来用 `where_is` 查一下。

<tool_call>
{"name": "where_is", "arguments": {"name": "python"}}
</tool_call>"#;
        assert_eq!(tagged_tool_call(raw).as_deref(), Some("where_is"));

        // 模型自己编的名字，也照样认——关着的时候没有合法名字这回事
        let invented = r#"<tool_call>{"name": "deepai_launch_program", "arguments": {"name": "微信"}}</tool_call>"#;
        assert_eq!(
            tagged_tool_call(invented).as_deref(),
            Some("deepai_launch_program")
        );

        // 全角冒号、单引号、换行：和上面那条共用 squeeze，写法不该影响结论
        let messy = "<tool_call>\n{'name'：'where_is'，'arguments'：{}}\n</tool_call>";
        assert_eq!(tagged_tool_call(messy).as_deref(), Some("where_is"));
    }

    /// 反过来：只有标签、或者只有散文提到工具名，都不算。
    ///
    /// 这一条只在关着的时候用，但误判的代价仍然是「把一条正常回答当成假的」
    /// （用户看到一句多余的提醒、那条消息在下一轮上下文里被撤掉），所以形状还是要严。
    #[test]
    fn a_tagged_call_still_needs_the_call_half() {
        // 只有标签和名字，没有参数格 → 多半在讲格式
        assert!(tagged_tool_call(r#"<tool_call>{"name": "where_is"}</tool_call>"#).is_none());
        // 没有标签，只是散文里提到工具名
        assert!(tagged_tool_call("我可以用 where_is 查一下。").is_none());
        // 有 arguments，但没有任何模板标签 → 不是模板
        assert!(tagged_tool_call(r#"例如 {"name": "where_is", "arguments": {}}"#).is_none());
        assert!(tagged_tool_call("").is_none());
    }

    /// 实测原文（`564526e8`，10-16 06:41:50）。**那一轮的 `tools_json` 是 NULL**
    /// ——换句话说它压根没调工具，这段「结果」没有任何东西给它背书。
    /// 中间几项文件列表略去，其余一个字没改。
    #[test]
    fn the_replayed_result_sample_is_recognized() {
        let raw = r#"好的，我来查看你的工作目录。

```json
{
  "result": {
    "tool": "kivai_list_dir",
    "status": "ok",
    "output": [
      { "name": "big.log", "size": "10.8 KB" },
      …略…
      { "name": "src-tauri", "type": "directory" }
    ]
  }
}
```

这个目录 `C:\Users\demo\AppData\Local\Temp\Kivai 测试目录` 里有这些东西："#;
        assert_eq!(
            text_shaped_tool_result(raw, NAMES).as_deref(),
            Some("kivai_list_dir")
        );
        // 同一段文本**不该**被认成「写在正文里的调用」：它没有 `name` + `arguments`
        // 那一对。两条路各认各的，认串了结论会完全相反（一个要他换模型，
        // 一个要他别信上面那段）。
        assert!(text_shaped_tool_call(raw, NAMES).is_none());
    }

    /// 结果那条判据比调用那条宽松（误判只是多一句提醒，而且那句提醒本身是真的），
    /// 所以更得把「只有名字」这一档钉死：介绍工具、引用格式的时候都会出现 `tool: kivai_x`。
    #[test]
    fn a_result_shape_needs_the_result_half_too() {
        // 只有 tool 那一格 → 不算
        assert!(text_shaped_tool_result(r#"工具 {"tool": "kivai_list_dir"}"#, NAMES).is_none());
        // 有 status，但工具名不是我们的 → 不算
        assert!(text_shaped_tool_result(r#"{"tool": "read_file", "status": "ok"}"#, NAMES).is_none());
        // 前缀撞名，同 `has_name_value` 那条规矩 → 不算
        assert!(
            text_shaped_tool_result(r#"{"tool": "kivai_list_dir_2", "status": "ok"}"#, NAMES)
                .is_none()
        );
        // 正经回答（提都没提结果） → 不算
        assert!(text_shaped_tool_result("目录里有三个文件，要我读哪个？", NAMES).is_none());
        // `tools:` / `tool_call_id:` 不能被当成 `tool:` 那一格
        assert!(
            text_shaped_tool_result(r#"{"tools": ["kivai_list_dir"], "status": "ok"}"#, NAMES)
                .is_none()
        );
        // 单引号、全角冒号照样认（`squeeze` 的活）
        assert_eq!(
            text_shaped_tool_result("{'tool'：'kivai_read_file'，'status'：'ok'}", NAMES).as_deref(),
            Some("kivai_read_file")
        );
    }

    /// 实测原文（`c79d6815`，10-16 06:09:49，这一轮**有**一次真实调用）。
    ///
    /// 那个围栏没有闭合——不管的话 markdown 会把后面整段正常回答当代码渲染成一个灰框。
    #[test]
    fn a_debris_fence_is_dropped_and_the_answer_after_it_survives() {
        let raw = "好的，我来查看你的工作目录。\n\n```json\n}\n</tool_call>\n\n\
                   这个目录里有以下文件和目录：\n\n- `sub/`\n- `big.log` — 10.8 KB\n";
        let got = strip_template_debris(raw);

        assert_eq!(
            got,
            "好的，我来查看你的工作目录。\n\n\
             这个目录里有以下文件和目录：\n\n- `sub/`\n- `big.log` — 10.8 KB"
        );
        // 围栏、`}`、`</tool_call>` 一个字都没留下
        assert!(!got.contains("```"));
        assert!(!got.contains("tool_call"));
        // 「我先看一下」和后面的回答之间那个空行得留着——段落不能粘成一坨
        assert!(got.contains("。\n\n这个目录"));
    }

    /// 围栏正常闭合的那种残渣块，连收尾的那行 ` ``` ` 一起清掉。
    #[test]
    fn a_closed_debris_fence_takes_its_closer_with_it() {
        let got = strip_template_debris("看这里：\n\n```\n}\n</tool_call>\n```\n\n好了。");
        assert_eq!(got, "看这里：\n\n好了。");
    }

    /// 反过来：**有内容**的围栏一个字都不许动。
    ///
    /// 两个「一行里全是符号」的例子都在这里——```` ```json ```` 里放个 `{}` 讲空对象、
    /// 只关掉一个花括号的一行代码。它们和残渣在符号层面长得一样，**区别只在于有没有
    /// 模板标签**，所以这条判据必须要求标签（见函数文档里那段「取向正好相反」）。
    #[test]
    fn fences_with_real_content_are_left_alone() {
        for raw in [
            "目录长这样：\n\n```json\n{\n  \"name\": \"kivai_list_dir\",\n  \"arguments\": {\"path\": \"E:\\\\tmp\"}\n}\n```\n",
            "空对象长这样：\n\n```json\n{}\n```\n",
            "```\n}\n```\n",
            "围栏里有真东西：\n\n```\n}\n{\"a\": 1}\n```\n",
        ] {
            assert_eq!(strip_template_debris(raw), raw.trim_end(), "被动了：{raw}");
        }
    }

    /// 只在围栏里动手：正文里孤零零一个 `}`（在说 JSON 语法、在贴报错）原样留着。
    #[test]
    fn stray_symbols_outside_a_fence_are_left_alone() {
        let raw = "你多打了一个右括号：\n}\n就是这个位置。";
        assert_eq!(strip_template_debris(raw), raw);
    }

    /// 那段「写在正文里的调用」**不能**被清理规则吃掉——它也是 ` ```json ` 包着的。
    ///
    /// 两条规则在同一段文本上打架的话，症状是「模板调用偶尔认不出来」，很难查。
    #[test]
    fn the_call_template_is_not_treated_as_debris() {
        let raw = "好的，我来查看你的工作目录。\n\n```json\n\
                   {{\"name\": \"kivai_list_dir\", \"arguments\": {\"path\": \"E:\\\\tmp\"}}}\n\
                   </tool_call>";
        assert_eq!(strip_template_debris(raw), raw);
        assert_eq!(
            text_shaped_tool_call(raw, NAMES).as_deref(),
            Some("kivai_list_dir")
        );
    }

    /// 推理预算抬高的 `max_tokens` 撞上模型自己的输出上限时，要给出可操作的方向
    /// （调接入点的 max_tokens 或降推理等级），而不是只贴一句英文原话；同时
    /// 分类仍是 `Other`，不能把模型锁进能力缓存。
    #[test]
    fn output_limit_errors_get_an_actionable_hint() {
        let e = http_failure(
            "发起对话",
            "https://api.anthropic.com/v1/messages",
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 9216 > 8192, which is the maximum allowed number of output tokens for claude-3-5-sonnet-20241022"}}"#,
            None,
        );
        let msg = e.to_string();
        assert_eq!(e.failure_kind(), FailureKind::Other, "实际：{msg}");
        assert!(msg.contains("输出上限"), "要给出可操作方向，实际：{msg}");
        assert!(msg.contains("推理等级"), "要提到降档这条退路，实际：{msg}");
        assert!(msg.contains("max_tokens"), "要指到接入点设置项，实际：{msg}");

        // 思考签名类 400 不能被这句抢走提示（它走形状兼容那段）。
        let sig = http_failure(
            "发起对话",
            "https://api.anthropic.com/v1/messages",
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0.thinking.signature: Field required"}}"#,
            None,
        );
        let sig_msg = sig.to_string();
        assert!(!sig_msg.contains("输出上限"), "实际：{sig_msg}");
        assert!(sig_msg.contains("思考签名"), "实际：{sig_msg}");
    }

    /// 认不出来的 body 仍然要原样带出来，不能吞成一句「失败了」。
    #[test]
    fn http_failure_keeps_unrecognized_bodies() {
        let e = http_failure(
            "连接",
            "http://127.0.0.1:9/models",
            500,
            "<html>bad gateway</html>",
            None,
        );
        let msg = e.to_string();
        assert!(msg.contains("bad gateway"), "实际：{msg}");
    }

    // ─────────────────── 工具调用碎片的四种形状 ───────────────────
    //
    // 这四条对应 `ToolCallAccumulator` 上写的那四种情况。它们全是**离线**的：
    // 拼错的症状（「参数永远是 {}」「偶尔解析失败」）是偶发的，真机上跑一次碰不到
    // 不代表没问题，只能靠这里逐形状锁住。

    /// 形状一：标准分片。`name` 只在首片出现，`arguments` 从 JSON 中间断开。
    ///
    /// 这是必须支持的形状，也是「拿 name 当归并键」会立刻崩掉的形状——
    /// 后面那些碎片根本没有 name。
    #[test]
    fn accumulator_standard_split() {
        let mut a = ToolCallAccumulator::new();
        a.push_delta(Some(0), Some("call_abc"), Some("kivai_read_file"), Some(""));
        a.push_delta(Some(0), None, None, Some(r#"{"pa"#));
        a.push_delta(Some(0), None, None, Some(r#"th": "#));
        a.push_delta(Some(0), None, None, Some(r#""E:\\a.txt"}"#));

        let got = a.finish();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "call_abc");
        assert_eq!(got[0].name, "kivai_read_file");
        // 断成四片也要拼回一个**能解析的** JSON —— 断点落在字符串字面量中间，
        // 边收边 parse 的实现会在第二片就失败。
        let v: serde_json::Value = serde_json::from_str(&got[0].arguments).expect("拼回来要是合法 JSON");
        assert_eq!(v["path"], r"E:\a.txt");
    }

    /// 形状二：一次给全（DeepSeek 实测如此）。
    #[test]
    fn accumulator_whole_call_in_one_chunk() {
        let mut a = ToolCallAccumulator::new();
        a.push_delta(
            Some(0),
            Some("call_1"),
            Some("kivai_list_dir"),
            Some(r#"{"path":"E:\\proj"}"#),
        );
        let got = a.finish();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].arguments, r#"{"path":"E:\\proj"}"#);
    }

    /// 形状三：`index` 从 1 开始。
    ///
    /// 有的实现就是这么发的。拿 index 当 Vec 下标、或者拿「第几个碎片」当键的实现
    /// 会在这里错位，症状是把两次调用的参数混在一起。
    #[test]
    fn accumulator_index_starts_at_one() {
        let mut a = ToolCallAccumulator::new();
        a.push_delta(Some(1), Some("call_1"), Some("kivai_list_dir"), Some(r#"{"path":"#));
        a.push_delta(Some(1), None, None, Some(r#""E:\\p"}"#));
        a.push_delta(Some(2), Some("call_2"), Some("kivai_read_file"), Some(r#"{"path":"E:\\q.txt"}"#));

        let got = a.finish();
        assert_eq!(got.len(), 2, "两次调用不能被并成一次：{got:?}");
        assert_eq!(got[0].name, "kivai_list_dir");
        assert_eq!(got[0].arguments, r#"{"path":"E:\\p"}"#);
        assert_eq!(got[1].name, "kivai_read_file");
    }

    /// 形状四：压根没有 `index`。
    ///
    /// 靠「带 name 就是新的一次、不带就是接着上一条」判。这条是**唯一**能区分
    /// 续片归属的线索，所以测试要把它两种分支都走一遍。
    #[test]
    fn accumulator_without_index_field() {
        let mut a = ToolCallAccumulator::new();
        // 第一条：带 name → 开新槽
        a.push_delta(None, None, Some("kivai_list_dir"), Some(r#"{"path":"E:\\p"}"#));
        // 第二条：也带 name → 另开一槽（不能并到第一条上）
        a.push_delta(None, None, Some("kivai_read_file"), Some(r#"{"path":"#));
        // 第三条：不带 name → 接着**最后一个**槽
        a.push_delta(None, None, None, Some(r#""E:\\q.txt"}"#));

        let got = a.finish();
        assert_eq!(got.len(), 2, "两条不同的调用不能被并成一条：{got:?}");
        assert_eq!(got[0].name, "kivai_list_dir");
        assert_eq!(got[0].arguments, r#"{"path":"E:\\p"}"#);
        assert_eq!(got[1].name, "kivai_read_file");
        assert_eq!(got[1].arguments, r#"{"path":"E:\\q.txt"}"#, "续片要接在最后那条上");
    }

    /// 缺 `id` 要补一个：Ollama 压根不给 id，而下一轮请求要用它把工具结果指回去。
    /// 缺 `arguments` 要兜成 `{}`，别让下游收到字符串 `"null"` 当成一次解析失败。
    #[test]
    fn accumulator_fills_in_missing_id_and_arguments() {
        let mut a = ToolCallAccumulator::new();
        a.push_whole(None, "kivai_open", String::new());
        a.push_whole(None, "kivai_list_dir", "{}".to_string());

        let got = a.finish();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].arguments, "{}", "空参数要兜成空对象");
        // id 唯一就够了，具体是什么无所谓
        assert!(!got[0].id.is_empty() && !got[1].id.is_empty());
        assert_ne!(got[0].id, got[1].id, "补出来的 id 必须互不相同");
    }

    /// 没有任何调用时是空的——两个 provider 的「一个字都没返回」兜底都拿它当判据。
    #[test]
    fn accumulator_empty_means_no_calls() {
        let a = ToolCallAccumulator::new();
        assert!(a.is_empty());

        // 只有 id 没有 name 的碎片不算一次调用（形状没认出来 / 空片）
        let mut a = ToolCallAccumulator::new();
        a.push_delta(Some(0), Some("call_1"), None, Some(""));
        assert!(a.is_empty());
        assert!(a.finish().is_empty());
    }

    /// 只重试**网关自己的临时故障**；服务商明确回答的 4xx 重试多少次都一样。
    #[test]
    fn only_transient_statuses_are_retried() {
        for code in [500, 502, 503, 504, 529] {
            assert!(
                retryable_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} 是服务端临时故障"
            );
        }
        for code in [400, 401, 402, 404, 408, 429] {
            assert!(
                !retryable_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} 不该重试"
            );
        }
    }

    /// 第一条连接被对端直接关掉时，要自动再开一条并成功。
    ///
    /// 这就是「停一会儿再发第一句失败、重发就好」的那条路：复用到的长连接已经
    /// 被网关回收，POST 发不出去，而用户什么都没看到。
    #[tokio::test]
    async fn a_connection_dropped_before_the_response_is_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            // 第一次：收下请求就关掉，模拟被回收的长连接
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut buf).await;
            drop(s);
            // 第二次：正常回一个响应
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut buf).await;
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().build().unwrap();
        let url = format!("http://{addr}/");
        let resp = send_with_retry(|| client.post(&url).body("x"), "测试", &url)
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        server.await.unwrap();
    }

    /// 两个协议都要能在「响应头已到、正文一直不吐」的时候被取消。
    ///
    /// 这正是旧写法的窟窿：`while let Some(..) = stream.next().await` 只在
    /// **收到下一块之后**才检查取消，模型/网关静默时点停止毫无反应。这里用
    /// 裸 TCP：除了「函数有没有及时返回」，还要看「socket 有没有真的关掉」。
    #[tokio::test]
    async fn cancelling_a_silent_stream_returns_and_closes_the_connection() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for protocol in [Protocol::OpenAi, Protocol::Ollama] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                // 先把请求读掉，再回响应头；正文一个字节都不发。
                let _ = socket.read(&mut buf).await;
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                // 客户端取消后应该断开。RST 和 FIN 都算断（Windows 上取决于
                // 还有没有未读数据）；只有「又读到了新字节」才说明没关。
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => true,
                    Ok(_) => false,
                }
            });

            let client = reqwest::Client::builder().build().unwrap();
            let sink: Channel<crate::domain::StreamEvent> =
                Channel::new(|_body: tauri::ipc::InvokeResponseBody| Ok(()));
            let cancel = tokio_util::sync::CancellationToken::new();
            let background = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                background.cancel();
            });

            let base_url = format!("http://{addr}");
            let messages = vec![crate::domain::ChatMessage::user("你好")];
            let started = std::time::Instant::now();
            let outcome = chat_stream(
                &client,
                protocol,
                ChatRequest {
                    base_url: &base_url,
                    api_key: None,
                    model: "test",
                    messages: &messages,
                    thinking: ThinkingLevel::Auto,
                    tools: None,
                    context_window: None,
                    max_tokens: None,
                },
                &sink,
                cancel,
            )
            .await
            .expect("取消不是错误，应该带着空/半截结果返回");

            assert!(outcome.text.is_empty(), "{protocol:?}");
            assert!(outcome.tool_calls.is_empty(), "{protocol:?}");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{protocol:?} 取消后还挂在流上：{:?}",
                started.elapsed()
            );
            assert!(server.await.unwrap(), "{protocol:?} 取消后必须关掉连接");
        }
    }

    /// Anthropic 文档里给人的是整条 `/v1/messages`；粘进来也要落回根地址。
    #[test]
    fn normalize_base_strips_pasted_anthropic_endpoint_tails() {
        let cases = [
            (
                "https://api.anthropic.com/v1/messages",
                "https://api.anthropic.com",
                "Messages 对话地址",
            ),
            (
                "https://api.anthropic.com/v1/messages/count_tokens",
                "https://api.anthropic.com",
                "数 token 地址（尾巴更长，要先剥）",
            ),
            (
                "https://my-gateway.example.com/messages",
                "https://my-gateway.example.com",
                "代理只给了 /messages",
            ),
        ];
        for (input, want, why) in cases {
            assert_eq!(normalize_base(input), want, "「{why}」没处理对：{input}");
        }
    }

    /// 官方 Key 和官方域名都指向 Anthropic，必须排在最前面，否则会被
    /// OpenAI 兼容探测先吃掉（Anthropic 也接受部分 OpenAI 形状的代理请求，
    /// 但原生 Messages 才是我们要的）。
    #[test]
    fn probe_order_prefers_anthropic_for_ant_key_or_host() {
        assert_eq!(
            probe_order("https://api.anthropic.com", Some("sk-ant-xxx")),
            vec![Protocol::Anthropic, Protocol::Ollama, Protocol::OpenAi]
        );
        assert_eq!(
            probe_order("https://api.anthropic.com", Some("sk-something-else")),
            vec![Protocol::Anthropic, Protocol::Ollama, Protocol::OpenAi]
        );
    }

    /// 普通 Key 且 host 没有提示时不能贸然先打 Anthropic：大多数接入点是
    /// OpenAI 兼容的，先试它才不会平白多两次失败请求。Anthropic 放最后兜底。
    #[test]
    fn probe_order_puts_anthropic_last_without_ant_key() {
        assert_eq!(
            probe_order("https://api.deepseek.com", Some("sk-normal")),
            vec![Protocol::Ollama, Protocol::OpenAi, Protocol::Anthropic]
        );
        // 没 Key 的本地地址更没必要试 Anthropic。
        assert_eq!(
            probe_order("http://127.0.0.1:11434", None),
            vec![Protocol::Ollama, Protocol::OpenAi]
        );
    }

    #[tokio::test]
    async fn embed_rejects_anthropic_with_clear_message() {
        let err = embed(
            &reqwest::Client::new(),
            Protocol::Anthropic,
            "https://api.anthropic.com",
            Some("test-key"),
            "claude-test",
            &["你好".to_string()],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("embedding"), "{err}");
    }

    fn usage(output: Option<u64>, reasoning: Option<u64>) -> GenStats {
        GenStats {
            output_tokens: output,
            reasoning_tokens: reasoning,
            ..GenStats::default()
        }
    }

    /// 思考占输出一半以上时，提示要说清预算被思考吃了，并给出占比和数字；
    /// 还教「接着说完」的旧文案在这个场景里会误导。
    #[test]
    fn length_note_names_reasoning_when_it_ate_the_budget() {
        let note =
            truncated_note_for(FinishReason::Length, Some(&usage(Some(65_536), Some(62_000))))
                .unwrap();
        assert!(note.contains("思考"), "{note}");
        assert!(note.contains("94%"), "{note}");
        assert!(note.contains("62000"), "{note}");
        assert!(note.contains("推理等级"), "{note}");
        assert!(note.contains("先把预算花光"), "{note}");
    }

    /// 思考不到一半、或服务商没报 reasoning：退回原来那句，不猜原因。
    #[test]
    fn length_note_stays_generic_without_dominant_reasoning() {
        for stats in [
            usage(Some(10_000), Some(4_999)),
            usage(Some(10_000), None),
            usage(None, Some(10_000)),
        ] {
            let note = truncated_note_for(FinishReason::Length, Some(&stats)).unwrap();
            assert!(note.contains("长度上限"), "{note}");
            assert!(!note.contains("思考"), "{note}");
        }
        let note = truncated_note_for(FinishReason::Length, None).unwrap();
        assert!(note.contains("长度上限"), "{note}");
    }

    /// 内容审核不受 usage 影响；正常停下没有提示。
    #[test]
    fn other_finish_reasons_ignore_usage() {
        let note =
            truncated_note_for(FinishReason::ContentFilter, Some(&usage(Some(1), Some(1))))
                .unwrap();
        assert!(note.contains("内容审核"), "{note}");
        assert!(!note.contains("思考"), "{note}");
        assert!(truncated_note_for(FinishReason::Stop, None).is_none());
        assert!(truncated_note_for(FinishReason::Stop, Some(&usage(Some(1), Some(1)))).is_none());
    }
}
