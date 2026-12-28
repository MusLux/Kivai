//! 前后端共享的领域类型。
//!
//! 所有 `Serialize` 出去的结构体统一走 camelCase，前端拿到的字段名就是 JS 习惯的写法；
//! 枚举统一转小写字符串，方便前端直接比较。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 接入点属于本地还是云端。
///
/// 这个区分**只影响界面上的分组和提示文案**（比如云端才会要求填 API Key），
/// 不影响协议选择——协议是探测出来的，跟本地/云端无关：
/// 你完全可以拿一个 OpenAI 兼容的自建服务当本地模型。
// 用 snake_case 而不是 lowercase：`ThirdParty` 必须序列化成前端认识的
// `third_party`（lowercase 会变成 `thirdparty`）。其余变体两种写法相同。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    /// 老版本建的本机接入点。新界面不再产出这个值，读到它按自定义服务商显示。
    Local,
    /// 老版本建的云端接入点。新界面不再产出这个值，读到它按自定义服务商显示。
    Cloud,
    /// 随安装包分发的内置 embedding 模型（目前只有 embedding 会用）。
    ///
    /// 聊天接入点永远不会是这个值：内置的是 `bge-small-zh-v1.5`，一个 24MB
    /// 的向量模型，不是聊天模型。
    Builtin,
    /// 用户自己填地址、协议和模型的「自定义模型 API」。
    Custom,
    /// 我们内置维护的第三方模型服务商（目前只有 DeepSeek）。
    /// 协议和默认模型由随包目录（`builtin/providers.json`）定义，用户不能改协议。
    ThirdParty,
}

impl EndpointKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EndpointKind::Local => "local",
            EndpointKind::Cloud => "cloud",
            EndpointKind::Builtin => "builtin",
            EndpointKind::Custom => "custom",
            EndpointKind::ThirdParty => "third_party",
        }
    }

    /// 数据库里存的文本值。认不出来的一律当自定义服务商——这个值只影响界面
    /// 怎么分组，不影响协议和调用。
    pub fn from_db(s: &str) -> Self {
        match s {
            "local" => EndpointKind::Local,
            "cloud" => EndpointKind::Cloud,
            "builtin" => EndpointKind::Builtin,
            "third_party" => EndpointKind::ThirdParty,
            _ => EndpointKind::Custom,
        }
    }
}

/// 探测出来的接口协议。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Ollama 原生接口：`/api/tags` 列模型，`/api/chat` 出 NDJSON 流
    Ollama,
    /// OpenAI 兼容接口：`/v1/models` 列模型，`/v1/chat/completions` 出 SSE 流
    OpenAi,
    /// Anthropic 原生 Messages API：`/v1/models` 列模型，`/v1/messages` 出 SSE 流
    Anthropic,
    /// OpenAI Responses API：`/v1/models` 列模型，`/v1/responses` 出 SSE 事件流
    ///
    /// `rename_all = "lowercase"` 会把它拼成 `openairesponses`，和界面/文件里
    /// 的写法对不上，必须显式改名。
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Ollama => "ollama",
            Protocol::OpenAi => "openai",
            Protocol::Anthropic => "anthropic",
            Protocol::OpenAiResponses => "openai-responses",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "ollama" => Protocol::Ollama,
            "anthropic" => Protocol::Anthropic,
            // 旧数据库里没有这个值；漏掉这一行会把 Responses 接入点静默降级成
            // Chat Completions，发到 `/chat/completions` 上只会得到难懂的 404/400。
            "openai-responses" => Protocol::OpenAiResponses,
            _ => Protocol::OpenAi,
        }
    }

    /// 协议自身能不能翻译推理等级（不依赖服务商目录）。
    ///
    /// Responses 有 `reasoning.effort`，Anthropic 有 `thinking.budget_tokens`，
    /// Ollama 有 `think`；OpenAI 兼容流式没有统一字段，只有目录里声明了
    /// [`ChatThinking`] 的服务商才能显示档位控件。
    pub fn has_native_thinking(self) -> bool {
        matches!(
            self,
            Protocol::OpenAiResponses | Protocol::Anthropic | Protocol::Ollama
        )
    }

    /// 界面上给人看的名字
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Ollama => "Ollama 原生",
            Protocol::OpenAi => "OpenAI 兼容",
            Protocol::Anthropic => "Anthropic Messages",
            Protocol::OpenAiResponses => "OpenAI Responses",
        }
    }
}

/// 接入点的协议覆盖：用户手动纠正探测结果。
///
/// 探测仍是自动诊断，覆盖只决定**保存后实际调用哪个适配器**。只给
/// OpenAI 兼容和 Anthropic Messages 两种可选项；Ollama 仍靠探测识别，
/// 没有“强制 Ollama”——它的地址形状和其它两家差得太远，选错只会更难查。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolOverride {
    /// 用探测结果。
    #[default]
    Auto,
    OpenAi,
    Anthropic,
}

impl ProtocolOverride {
    /// 覆盖生效后的协议。`Auto` 原样返回探测值。
    ///
    /// 设置值已按协议规则持久化；当前调用点只有测试，先保留解析入口。
    #[allow(dead_code)]
    pub fn resolve(self, detected: Protocol) -> Protocol {
        match self {
            ProtocolOverride::Auto => detected,
            ProtocolOverride::OpenAi => Protocol::OpenAi,
            ProtocolOverride::Anthropic => Protocol::Anthropic,
        }
    }
}

/// 会话的推理等级。
///
/// 这是 Kivai 自己的词汇，不是各协议支持档位的交集：`Auto` = 不干涉、
/// `Off` = 明确关闭、其余 = 明确要多少推理。具体写成什么字段由适配器翻译
/// （Anthropic 的 `thinking.budget_tokens`、Ollama 的 `think` 字符串等）；
/// 协议表达不了的档位就省略字段、按它自己的默认走，**不回头砍这里的枚举**。
///
/// DB 里的文本值用 `as_str`/`from_str` 往返，未知值回 `Auto`。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    /// 不干涉，模型/服务商默认怎么想就怎么想。
    #[default]
    Auto,
    /// 明确关闭。各家协议写法不同，由适配器翻译。
    Off,
    /// 极简推理。
    Minimal,
    /// 轻量推理。
    Low,
    /// 中等推理。
    Medium,
    /// 深度推理。
    High,
}

impl ThinkingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            ThinkingLevel::Auto => "auto",
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "off" => ThinkingLevel::Off,
            "minimal" => ThinkingLevel::Minimal,
            "low" => ThinkingLevel::Low,
            "medium" => ThinkingLevel::Medium,
            "high" => ThinkingLevel::High,
            _ => ThinkingLevel::Auto,
        }
    }

    /// 用户是不是**明确要求**打开思考。
    ///
    /// `Auto` 表示「不干涉服务商默认」，`Off` 表示关闭，两者都不算。对只支持
    /// 开/关的服务商（目录声明 `chat_template_kwargs` 的那类），这两档都不发
    /// 字段——官方默认就是关。
    pub fn wants_thinking(self) -> bool {
        matches!(
            self,
            ThinkingLevel::Minimal
                | ThinkingLevel::Low
                | ThinkingLevel::Medium
                | ThinkingLevel::High
        )
    }
}

/// Anthropic Messages 专属设置。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AnthropicSettings {
    /// 每次主对话请求的 `max_tokens`。`None` = 适配器默认（8192）。
    ///
    /// 只作用于主对话/工具循环/子 Agent；后台整理用各自的 `CompleteOptions`。
    pub max_tokens: Option<u32>,
}

/// 接入点的协议专属设置，存在 `endpoints.settings_json`。
///
/// **这里没有模型字段，也不许加。** 模型属于会话（`sessions.endpoint_id/model`），
/// 新会话沿用上一次会话的选择；接入点只描述“怎么连、按哪种协议调”。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct EndpointSettings {
    pub protocol_override: ProtocolOverride,
    pub anthropic: AnthropicSettings,
}

/// 模型这一轮**为什么**停下来。
///
/// 这是协议里最容易被忽略、却最影响正确性的一项：`stop` 是「说完了」，`length`
/// 是「被长度上限砍断了」。两者的正文看起来一样，但如果把 `length` 当最终回答，
/// 用户得到的就是一句断在半截的话；如果这一轮还带着工具调用，参数更可能只流了
/// 一半——照着执行等于按一份残缺的指令动手。
///
/// 认不出来的一律 `Unknown`：**不猜**。猜错的代价比不认更大（见 agent 里那条处理）。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum FinishReason {
    /// 服务商没给，或者给的词我们没见过。
    #[default]
    Unknown,
    /// 正常说完。
    Stop,
    /// 撞到输出长度上限，内容被截断。
    Length,
    /// 这一轮停在工具调用上（OpenAI 系的 `tool_calls`）。
    ToolCall,
    /// 被服务商的内容审核拦下。
    ContentFilter,
    /// 认得出是「停了」，但不在上面几类里。保留原词，排查时能看见。
    Other,
}

// 各协议的停止原因映射放在各自的适配器里（openai.rs / ollama.rs / anthropic.rs），
// canonical 层不认识任何厂商的字符串。

/// 一个服务商目录里的模型。
///
/// 字段和 `models.yml` 一一对应（`contextWindow` / `maxTokens`），
/// 只留 Kivai 真正用得到的几项：ID、显示名、上下文窗口、最大输出。
/// **没有输入类型**：这一轮不做多模态声明。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderModel {
    /// 发给服务商的模型 id，比如 `deepseek-v4-pro`。
    pub id: String,
    /// 界面上显示的名字。空 = 按 id 显示。
    pub name: String,
    /// 0 = 没填；调用时回退到通用兜底值 64000。
    pub context_window: u32,
    /// 0 = 没填，请求里不写输出上限；Anthropic 协议回退到旧的
    /// `settings.anthropic.max_tokens`（它的 `max_tokens` 不能缺）。
    pub max_tokens: u32,
    /// 视频接口家族（`generic` / `agnes`）。只有视频生成工具用得到；
    /// 不填时按模型名 / 接入点域名推断，所以老的 `models.yml` 不用改。
    /// 故意存成字符串而不是枚举：写错一个值不应该让整份配置同步失败。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_api: Option<String>,
}

/// 服务商上报缓存用量的字段路径（相对于响应里的 `usage` 对象）。
///
/// 只由发布方在 `builtin/providers.json` 里维护，不写 `models.yml`——它不是
/// 用户配置，而是「这家服务商怎么报缓存」的产品知识。路径按点分字段名书写，
/// 读取时按顺序取第一个数字，不做加总（同一个数的多个别名只能取一个）。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct CacheUsage {
    /// 缓存读取（命中）的候选路径。
    pub read: Vec<String>,
    /// 缓存写入的候选路径。
    pub write: Vec<String>,
}

impl CacheUsage {
    /// 没在目录里声明时按协议用的通用口径。
    ///
    /// OpenAI 兼容把嵌套的 `cached_tokens` 和 DeepSeek 的顶层
    /// `prompt_cache_hit_tokens` 都列上；写入同时容忍 Qwen 的两个同值别名。
    /// 自定义服务商不在目录里，走的就是这一份。
    pub fn protocol_default(protocol: Protocol) -> Self {
        let (read, write): (&[&str], &[&str]) = match protocol {
            Protocol::OpenAi => (
                &["prompt_tokens_details.cached_tokens", "prompt_cache_hit_tokens"],
                &[
                    "prompt_tokens_details.cache_creation_input_tokens",
                    "prompt_tokens_details.cache_write_tokens",
                ],
            ),
            Protocol::OpenAiResponses => (
                &[
                    "input_tokens_details.cached_tokens",
                    "prompt_tokens_details.cached_tokens",
                ],
                &[
                    "input_tokens_details.cache_write_tokens",
                    "input_tokens_details.cache_creation_input_tokens",
                ],
            ),
            Protocol::Anthropic => (
                &["cache_read_input_tokens"],
                &["cache_creation_input_tokens"],
            ),
            Protocol::Ollama => (&[], &[]),
        };
        Self {
            read: read.iter().map(|s| (*s).to_string()).collect(),
            write: write.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

/// 服务商目录里对「OpenAI 兼容对话流怎么打开思考」的声明。
///
/// 有些服务商（如 Agnes 3.0 Flash）默认不思考，必须在请求体里显式带
/// `chat_template_kwargs.enable_thinking = true` 才会返回 `reasoning_content`；
/// 而 Kivai 的 Chat 适配器没有统一字段。声明只写在这份随包目录里，代码只做
/// 通用合并，不写厂商特判。
///
/// 只描述「打开」：官方默认是关，所以 `Off` / `Auto` 两档都不发字段。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ChatThinking {
    /// 并进请求体 `chat_template_kwargs` 的开关，例如 `{"enable_thinking": true}`。
    ///
    /// 只允许布尔值，而且目前只支持这一种顶层形状；要支持别家再扩字段，
    /// 不开放任意请求体。
    pub chat_template_kwargs: Option<BTreeMap<String, bool>>,
}

/// 随包目录里一条内置服务商的参考定义。
///
/// 它不是用户配置：用户配置只存在于 `models.yml`。这份目录的作用是给新增
/// 第三方服务商时提供默认地址和默认模型目录，以及「恢复默认模型」。
/// 数据由发布方统一维护，编译进二进制，不写数据库。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderCatalogEntry {
    pub id: String,
    pub name: String,
    /// 官方默认协议。第三方服务商不提供协议选择。
    pub protocol: Protocol,
    pub base_url: String,
    /// 缓存用量的字段路径。缺省时按协议默认口径读。
    ///
    /// 不在 IPC 里下发：界面不需要知道统计字段长什么样。
    #[serde(default, skip_serializing)]
    pub cache_usage: Option<CacheUsage>,
    /// Chat 流式请求怎么显式打开思考。缺省 = 目录没声明，请求体一个字都不加。
    ///
    /// 不在 IPC 里下发：界面只需要 [`Endpoint::thinking_supported`] 那个布尔。
    #[serde(default, skip_serializing)]
    pub thinking: Option<ChatThinking>,
    pub models: Vec<ProviderModel>,
}

/// 一个用户配置好的模型接入点。
///
/// 注意这里**没有明文 api_key 字段**——密钥只存在 Rust 侧，前端永远拿不到，
/// 只用 `has_api_key` 告诉界面「已经配过 Key 了」。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub id: String,
    pub kind: EndpointKind,
    pub label: String,
    pub base_url: String,
    pub protocol: Protocol,
    pub has_api_key: bool,
    /// 0 = 没填，按 64000 兜底；否则是用户填的模型上下文窗口。
    ///
    /// 窗口只由用户声明，不按模型探测或学习。见
    /// [`crate::turn::endpoint_context_window`]。
    pub context_length: u32,
    /// 协议专属设置（协议覆盖、Anthropic `max_tokens`）。
    /// 迁移来的老接入点还留着它，作为模型目录里查不到时的兜底。
    pub settings: EndpointSettings,
    /// 这个服务商的模型目录。`models.yml` 是唯一事实来源；
    /// 这里只是启动/保存时同步过来的运行期镜像。
    pub models: Vec<ProviderModel>,
    /// 这个接入点能不能真正翻译「推理等级」。
    ///
    /// - Ollama / Anthropic / Responses 协议天然支持；
    /// - OpenAI 兼容流式没有统一字段，只有随包目录里声明了
    ///   [`ChatThinking`] 的服务商（按协议 + 地址匹配）才支持。
    ///
    /// 界面据此决定要不要显示档位控件；不支持的协议整块隐藏。
    pub thinking_supported: bool,
}

/// 探测某个地址的结果
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub protocol: Protocol,
    /// 给人看的协议名
    pub protocol_label: String,
    pub models: Vec<ModelInfo>,
    /// 建议的接入点名字（取主机名）
    pub suggested_label: String,
}

/// 模型大致是干什么的。
///
/// `/v1/models` **不返回模态**，只给一个 id，所以这里只能按名字猜。它只服务
/// 界面判断：对话/提炼选择器别把画图、做视频、转写的模型混进去（那正是 400 的
/// 来源），以及图像/视频/语音选择器只列对得上的模型。猜错的代价可控：媒体选择器
/// 有「显示全部」兜底（语音选择器没有，改用「手动填模型名」），真正调用失败时
/// 工具会把错误交回对话模型，整轮照常回答。
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    /// 预留给将来能报模态的接入点。当前分类器不会产出它——认不出来的都算
    /// `Unknown`，而两个聊天选择器把 `Unknown` 当文本模型用。
    #[allow(dead_code)]
    Text,
    Image,
    Video,
    /// 语音转写（ASR）模型。注意 `gpt-4o-audio-preview` 这类「音频生成」不算，
    /// 光凭名字里的 `audio` 区分不了，所以只匹配转写专属词。
    Audio,
    /// 配音（TTS）模型。和 ASR 分开：一个把声音变成字，一个把字变成声音，
    /// 选错槽位调用必 400。
    Speech,
    Unknown,
}

/// 按模型 id 猜模态。**先判视频再判图像**：`image-to-video` 这种名字两边都沾，
/// 视频关键词必须优先，否则图生视频会被错当成画图模型。音频放最后：`whisper`
/// 这类名字不会撞上图像/视频关键词，先判媒体也不会误伤。
pub fn classify_model(id: &str) -> ModelKind {
    let id = id.to_ascii_lowercase();

    const VIDEO: &[&str] = &[
        "video",
        "t2v",
        "i2v",
        "v2v",
        "veo",
        "sora",
        "kling",
        "seedance",
        "wan2",
        "hunyuanvideo",
        "cogvideo",
        "ltx-video",
    ];
    const IMAGE: &[&str] = &[
        "image",
        "dall-e",
        "dalle",
        "gpt-image",
        "flux",
        "stable-diffusion",
        "sdxl",
        "sd3",
        "kolors",
        "seedream",
        "imagen",
        "qwen-image",
        "wanx",
        "midjourney",
        "recraft",
        "ideogram",
        "nano-banana",
    ];
    /// 只放转写（ASR）专属词。**不要放裸 `audio`**：`gpt-4o-audio-preview` 是
    /// 音频生成；`tts`/`speech` 属于语音合成，见下面的 [`SPEECH`]。
    const AUDIO: &[&str] = &[
        "whisper",
        "transcri", // transcribe / transcription
        "asr",
        "speech-to-text",
        "speech2text",
        "sensevoice",
        "paraformer",
        "funasr",
        "wav2vec",
        "conformer",
        "moonshine",
        "stt-",
        "stt_",
        "stt.",
    ];
    /// 语音合成（TTS）专属词。**必须放在 [`AUDIO`] 之后判**：`speech_paraformer`
    /// 这类 ASR 名字里也有 `speech`，先判转写才不会把识别模型塞进配音槽位。
    /// `speech-to-text` 同理先被 AUDIO 收走。不要放裸 `speech`。
    const SPEECH: &[&str] = &[
        "tts",
        "text-to-speech",
        "text2speech",
        "speech-synthesis",
        "speech-synth",
        "cosyvoice",
        "sambert",
        "elevenlabs",
        "eleven_", // eleven_multilingual_v2 这类 ElevenLabs 模型 id
        "fishaudio",
        "fish-audio",
        "speech-0", // speech-01 / speech-02 这类厂商 id
        "speech_",
        "openai-tts",
        "azure-tts",
    ];

    if VIDEO.iter().any(|k| id.contains(k)) {
        ModelKind::Video
    } else if IMAGE.iter().any(|k| id.contains(k)) {
        ModelKind::Image
    } else if AUDIO.iter().any(|k| id.contains(k)) {
        ModelKind::Audio
    } else if SPEECH.iter().any(|k| id.contains(k)) {
        ModelKind::Speech
    } else {
        ModelKind::Unknown
    }
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    /// 体积（字节），Ollama 会报，OpenAI 兼容接口一般不报
    pub size: Option<u64>,
    /// 参数量/家族，如 "4B"、"qwen3"
    pub family: Option<String>,
    /// 按 id 猜出来的用途，见 [`classify_model`]。
    pub kind: ModelKind,
    /// 服务商在 `/v1/models` 里额外报的上下文窗口。
    ///
    /// OpenAI 规范没有这个字段，少数兼容服务商（OpenRouter 等）会自己加
    /// `context_length`。`None` = 没报，目录里也留空，运行时按 64K 兜底。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// 同上，服务商额外报的最大输出 token（`max_completion_tokens` /
    /// `max_output_tokens`）。`None` = 没报。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

#[cfg(test)]
mod model_kind_tests {
    use super::{classify_model, ModelKind};

    #[test]
    fn media_models_are_recognised_by_name() {
        assert_eq!(classify_model("agnes-image-2.1-flash"), ModelKind::Image);
        assert_eq!(classify_model("gpt-image-1"), ModelKind::Image);
        assert_eq!(classify_model("black-forest-labs/FLUX.1-dev"), ModelKind::Image);
        assert_eq!(classify_model("agnes-video-v2.0"), ModelKind::Video);
        assert_eq!(classify_model("seedance-1.0-pro"), ModelKind::Video);
    }

    #[test]
    fn video_wins_when_the_name_mentions_both() {
        // 图生视频的模型名两边都沾；先判视频，否则它会被塞进图像选择器。
        assert_eq!(classify_model("image-to-video"), ModelKind::Video);
        assert_eq!(classify_model("kling-image2video"), ModelKind::Video);
    }

    #[test]
    fn ordinary_chat_and_embedding_models_stay_unknown() {
        assert_eq!(classify_model("Qwen/Qwen2.5-7B-Instruct"), ModelKind::Unknown);
        assert_eq!(classify_model("deepseek-chat"), ModelKind::Unknown);
        assert_eq!(classify_model("text-embedding-3-small"), ModelKind::Unknown);
        assert_eq!(classify_model("qwen3.5:4b"), ModelKind::Unknown);
    }

    #[test]
    fn asr_models_are_recognised_by_name() {
        assert_eq!(classify_model("whisper-1"), ModelKind::Audio);
        assert_eq!(classify_model("whisper-large-v3"), ModelKind::Audio);
        assert_eq!(classify_model("gpt-4o-transcribe"), ModelKind::Audio);
        assert_eq!(classify_model("gpt-4o-mini-transcription"), ModelKind::Audio);
        assert_eq!(classify_model("SenseVoiceSmall"), ModelKind::Audio);
        assert_eq!(classify_model("iic/speech_paraformer-large_asr_nat-zh"), ModelKind::Audio);
        assert_eq!(classify_model("funasr-paraformer-zh"), ModelKind::Audio);
    }

    #[test]
    fn tts_models_are_recognised_as_speech() {
        assert_eq!(classify_model("gpt-4o-mini-tts"), ModelKind::Speech);
        assert_eq!(classify_model("tts-1"), ModelKind::Speech);
        assert_eq!(classify_model("speech-01"), ModelKind::Speech);
        assert_eq!(classify_model("cosyvoice-v2"), ModelKind::Speech);
        assert_eq!(classify_model("eleven_multilingual_v2"), ModelKind::Speech);
        assert_eq!(classify_model("elevenlabs-turbo"), ModelKind::Speech);
    }

    #[test]
    fn audio_generation_is_not_asr_and_not_tts() {
        // 名字里带 audio 不代表转写，也不代表合成：gpt-4o-audio 是实时对话音频，
        // 两个槽位都塞不进去。
        assert_eq!(classify_model("gpt-4o-audio-preview"), ModelKind::Unknown);
    }

    #[test]
    fn speech_named_asr_models_stay_asr() {
        // `speech_` 前缀是 ASR 模型命名的常见写法；判序必须是 AUDIO 先于 SPEECH。
        assert_eq!(
            classify_model("iic/speech_paraformer-large_asr_nat-zh"),
            ModelKind::Audio
        );
        assert_eq!(classify_model("speech-to-text"), ModelKind::Audio);
    }
}

/// 一张要随消息发给模型的图片。
///
/// `data` 是**裸 base64**（不带 `data:` 前缀）：两家协议都自己拼前缀
/// （OpenAI 要 `data:image/png;base64,…`，Ollama 只要裸串），所以中立层不偏向任何一家。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ImagePart {
    pub mime: String,
    pub data: String,
}

/// 一段可回传的思考内容。
///
/// 兼容 Anthropic 的思考块形状：
/// - Anthropic 的 `thinking` 块把签名放 `signature`；
/// - `redacted_thinking` 的 `data` 也放 `signature`，并用 `redacted = true` 区分；
/// - 没有签名的思考（OpenAI 的 `reasoning_content`、Ollama 的 `thinking`）只填 `text`，
///   回传时由适配器决定怎么处理。
///
/// `signature` 是**不透明载荷**，canonical 层不解析它。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ThinkingBlock {
    pub text: String,
    /// 服务商返回的思考签名；redacted 载荷也放这里。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// 这条来自 Anthropic 的 `redacted_thinking`，`text` 为空、`signature` 是原始 data。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
}

impl ThinkingBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            signature: None,
            redacted: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// 这条消息带上的图片。只有 `role == "user"` 会被两家协议写进请求体——
    /// OpenAI 的 `tool` 角色只收文本，Ollama 的 `images` 也只认 user 消息。
    ///
    /// 图片**不进数据库**：历史回放不带图（见 `turn::prepare`），这里只服务于
    /// 「这一轮」——包括工具刚截/读回来的那张图（`agent` 循环会为它补一条 user 消息）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    /// assistant 这一轮决定调用的工具。`None` 表示没调。
    ///
    /// ⚠️ **这两个字段的序列化形状是「存储形状」，不是「请求体形状」。**
    /// 两家协议对 tool_calls 的要求不一样（OpenAI 要 `{"id","type":"function",
    /// "function":{…,"arguments":"<JSON 文本>"}}`，Ollama 要
    /// `{"function":{…,"arguments":<JSON 对象>}}`），所以**不能**把这里直接
    /// serde 进请求体。请求体由各自的 `wire_messages` 拼（见 `provider/openai.rs`
    /// 和 `provider/ollama.rs`）。
    ///
    /// 这里存协议中立形状，理由有三条：DB 落库要一份不偏向任何一家的轨迹；
    /// `arguments` 是**原样的 JSON 文本**（流式累积时不能边收边 parse，见
    /// `ToolCallAccumulator`），parse 失败时也得原样留痕；回合回放时同一份历史
    /// 可能要被两家中的任何一家读走。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// 只有 `role == "tool"` 用：这条结果是在回应哪一次调用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// assistant 这一轮产生的思考块。协议中立，适配器各自决定怎么回传。
    ///
    /// 三态语义必须保留，别合并：
    /// - `None`：这一轮模型没输出推理字段（不是思考模式），请求里**不出现**这个键；
    /// - `Some(vec![])`：模型是思考模式、推理恰好为空，这个键必须带回。
    ///   DeepSeek 侧不能真发空串（V4+ 有实测拒绝），由 `wire_messages` 换成
    ///   非空占位；省略键则直接 400（"The `reasoning_content` in the thinking
    ///   mode must be passed back to the API"）。
    /// - `Some(blocks)`：真实思考块，`text`/`signature`/`redacted` 由各协议填。
    ///
    /// 这里只存**本轮循环里**拿到的真实推理。历史消息和回放块没有这个值（当时
    /// 没存），由 `provider/openai.rs` 的 `wire_messages` 在请求 DeepSeek 时
    /// 统一补非空占位——它校验的是请求里每一条 assistant 消息，缺任何一条都 400。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Vec<ThinkingBlock>>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            thinking: None,
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            thinking: None,
        }
    }
    /// 一条带图的用户消息。图片只在这个角色上被两家协议写进请求体。
    pub fn user_with_images(content: impl Into<String>, images: Vec<ImagePart>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            images,
            tool_calls: None,
            tool_call_id: None,
            thinking: None,
        }
    }
}

/// 一次工具调用。
///
/// `arguments` 是**原样的 JSON 文本**，不是解析后的对象。原因见 `ChatMessage`
/// 上那段说明——流式累积期间它会在一个 JSON 的中间断开，只能拼接。
/// 用的时候自己 `serde_json::from_str`，并**把失败当成一条工具结果回灌**，
/// 而不是让整轮失败（小模型吐出非法 JSON 是常态）。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// 一个可以交给模型的工具的声明。
///
/// 这是**协议中立的声明**，不是请求体形状：两家（OpenAI 兼容和 Ollama）在请求体里
/// 都要求外面再包一层 `{"type":"function","function":…}`，包法由
/// [`crate::provider::tools_json`] 统一负责。
///
/// 一开始以为 Ollama 要的是裸声明、可以拿这里的 `Serialize` 直接顶上去，被一条
/// 测试纠正了——所以那个函数才是唯一出路，别把这里直接序列化进请求体。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema，原样进请求体
    pub parameters: serde_json::Value,
}

/// 最近一次请求的上下文构成，给「上下文用量」浮窗分类用。
///
/// 取**这一轮最近一次请求**（含本轮已经追加的工具结果和轮内压缩摘要），
/// 和 `GenStats::context_tokens` 同一条口径。四项都按 `tokens::approx_tokens`
/// 估字数，和服务商实测不保证逐项相加相等——差额由前端单列为「估算误差」，
/// 不摊回任何一类。
///
/// 子 Agent 名单虽然在 system 消息里，但按用户的归属算「工具及子Agent」，
/// 所以 `system_tokens` 已经把它扣掉了，`tools_tokens` 已经把它加上了。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ContextBreakdown {
    /// system 消息里的固定内容：基础说明、记忆、技能索引、项目文档、计划尾部。
    /// 不含压缩摘要、不含子 Agent 名单。
    pub system_tokens: u64,
    /// 发给模型的工具声明（tools 数组，含 MCP/扩展/联网/媒体/子 Agent 编排工具）
    /// 加上子 Agent 名单那一段 system 文字。
    pub tools_tokens: u64,
    /// 请求里所有工具调用与结果：历史回放、本轮刚执行的都算。
    pub replay_tokens: u64,
    /// 上面 `replay_tokens` 里属于**工具参数**（assistant `tool_calls`）的部分，
    /// 剩下的都是工具结果。老消息没有这个字段（`None`），界面按整块显示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_args_tokens: Option<u64>,
    /// 压缩摘要那一段（含它前面的说明文字）。
    pub summary_tokens: u64,
}

/// 一次生成的统计，用于状态栏那个 tok/s。
///
/// 需要 `Deserialize`：它是序列化进 `messages.stats_json` 的，读会话历史时要解回来。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct GenStats {
    /// 输出 token。界面上显示为「输出 token」。
    pub output_tokens: Option<u64>,
    /// 这一轮**所有请求**的输入 token 之和（成本总账）。
    ///
    /// 一轮里有几次工具调用就有几次请求，每次都把整段对话重发一遍，所以这个数
    /// 会随轮次累加，**不能当上下文占用量用**：一次五轮工具调用的对话能把它
    /// 顶到窗口的几倍，而下一轮又掉回去。界面上显示为「输入 token」。
    pub prompt_tokens: Option<u64>,
    /// 这一轮**最近一次请求**的输入 token（含本轮已追加的工具结果）。
    ///
    /// 多轮之间不相加。上下文用量圆环、以及「下一轮会不会超预算」看的都是它。
    pub context_tokens: Option<u64>,
    /// 这一轮**最近一次请求**的上下文构成（同上，取最近的请求）。
    ///
    /// 老消息没有这个字段，`Option` 让它们照常反序列化；前端据此退回旧的
    /// 「系统提示词与工具」残差画法。
    pub context_breakdown: Option<ContextBreakdown>,
    /// 这一轮**第一次请求**从发出到收到第一个 token 的毫秒数（TTFT）。
    ///
    /// 和 `context_tokens` 一样只取第一次请求：工具轮次里后续请求的 TTFT
    /// 不反映用户感知到的等待。合并多轮时保留最早的非空值，不相加。
    /// 老消息没有这个字段，`Option` 让它们照常反序列化。
    pub first_token_ms: Option<u64>,
    pub duration_ms: u64,
    pub tokens_per_sec: Option<f64>,
    /// 输入里命中缓存（Anthropic `cache_read_input_tokens`、OpenAI `cached_tokens`）。
    /// 老消息没有这个字段，`Option` 让它们照常反序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// 写入缓存的输入（Anthropic `cache_creation_input_tokens`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// 输出里用于推理的 token（OpenAI `completion_tokens_details.reasoning_tokens`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// 单次超过 1024 token 的缓存漏命中之和（断点噪声不计）。
    ///
    /// `Some(0)` 表示这条请求比较过、没有漏命中；缺字段表示没参与比较
    /// （首个请求、压缩后的第一条，或老消息）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_missed_tokens: Option<u64>,
    /// 上述漏命中的次数（与 `cache_missed_tokens` 同进同出，`Some(0)` 表示量过）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_miss_count: Option<u64>,
    /// 可复用前缀：`min(上一请求输入, 本请求输入)`（Kivai 自算，非服务商口径）。
    ///
    /// 会话面板用 `Σcache_hit_tokens ÷ Σcache_base_tokens` 显示「可复用前缀
    /// 命中率」。和漏命中共用同一条比较链、同一个重置点：`Some(0)` 表示比较过，
    /// 缺字段表示没参与比较（首个请求、压缩后的第一条，或老消息）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_base_tokens: Option<u64>,
    /// 上述可比前缀里命中缓存的 token：`min(缓存读取, cache_base_tokens)`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_tokens: Option<u64>,
    /// 这次请求的漏命中是**回放改写**引起的：前缀和上一轮分叉，属预期，
    /// 不是服务商或 Kivai 的故障。缺字段/`false` 表示没有改写。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_miss_expected: bool,
}

/// 界面展开工具单步时展示的完整输出。
///
/// 这份**只给界面看**，和上下文管理完全无关：不进模型请求、不参与压缩/回放/
/// 预算，存工具结果文件表 `tool_result_files`（或内联在轮记录里）。超过
/// [`TOOL_OUTPUT_DISPLAY_MAX_BYTES`] 截断并标 `truncated`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutputRecord {
    pub call_id: String,
    pub output: String,
    pub truncated: bool,
}

/// 界面保存完整工具输出的上限（256 KB）。超出只保留前面这部分并标记截断。
pub const TOOL_OUTPUT_DISPLAY_MAX_BYTES: usize = 256 * 1024;

/// 按 char 边界截到上限以内。返回 `(文本, 是否被截断)`。
pub fn cap_tool_output(text: &str) -> (String, bool) {
    if text.len() <= TOOL_OUTPUT_DISPLAY_MAX_BYTES {
        return (text.to_string(), false);
    }
    let mut end = TOOL_OUTPUT_DISPLAY_MAX_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// 一条助手消息内部的有序内容块。
///
/// Kivai 一轮用户消息只落一条助手消息，但这一条里面是「先说一句 → 调工具 →
/// 再说一句」交替出来的。把顺序记在 `segments` 里，界面才能按真实顺序渲染；
/// `content`/`thinking` 仍然是拼好的整段文本，继续给模型、复制和旧代码用。
///
/// 工具块只存 id，详细参数和结局仍在 `messages.tools_json` 里——不复制一份，
/// 免得 diff 这类大字段在库里存两遍。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MessageSegment {
    Text { text: String },
    Thinking { text: String },
    Tool { id: String },
}

/// provider 产出的规范化内容事件。
///
/// 这一层**不带 UI 语义**：`index` 是这一次响应内部的块序号，由调用方（agent
/// 或基础轮）负责加上全局偏移、转成 `StreamEvent` 并决定怎么呈现。provider
/// 自己不认识 Channel，也不认识「第几轮」。
///
/// `*_end` 带的是权威内容：中间的 delta 只是追加，最终以 end 为准。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentEvent {
    TextStart {
        index: usize,
    },
    TextDelta {
        index: usize,
        text: String,
    },
    TextEnd {
        index: usize,
        text: String,
    },
    ThinkingStart {
        index: usize,
    },
    ThinkingDelta {
        index: usize,
        text: String,
    },
    ThinkingEnd {
        index: usize,
        text: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallDelta {
        index: usize,
        text: String,
    },
    ToolCallEnd {
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
}

/// 流式推送事件。
///
/// `tag = "event"` / `content = "data"` 决定了它在 JS 侧长这样：
/// `{ event: "delta", data: { text: "…" } }`
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "event",
    content = "data"
)]
pub enum StreamEvent {
    /// 开始生成，带上这一轮助手消息的 id，前端据此建占位气泡
    Started { message_id: String },
    /// 一轮里等某件耗时的事时的状态（目前是自动压缩、收工前的自动检查）。
    ///
    /// 空串 = 清除。文案由后端给，界面直接显示在空气泡的位置，不要按事件自己
    /// 编一句话——压缩/检查要跑多久后端最清楚。
    Status { text: String },
    /// 一次压缩已经成功落库：界面立刻在当前对话里插入压缩边界，不需要等这一轮
    /// 结束再重读会话。
    Compaction { boundary: CompactionBoundary },
    /// 这一轮在等名额/等同一工作目录前面的轮次。
    ///
    /// `ahead` 是前面大约还有几轮，至少 1。收到它时还没有 `Started`——用户消息
    /// 已经在库里，界面显示「排队中」即可；排队中按停止能取消。
    Queued { ahead: usize },
    // ── 内容块生命周期（每类都是 start → delta… → end）──
    //
    // `block` 是**整轮内**的全局块序号：一轮里可能有好几次请求（工具循环），
    // 每次响应内部从 0 开始，调用方加上之前的块数再发出来。界面靠它把
    // 文本、思考、工具调用按真实发生顺序放进 `PendingMessage.segments`。
    //
    // `*End` 带权威全文：provider 收流结束时给一次，前端可以拿它校正累计值；
    // 流中途断了也会由收集层补一个 end，已经生成的那半截不会失去顺序。
    TextStart {
        block: usize,
    },
    TextDelta {
        block: usize,
        text: String,
    },
    TextEnd {
        block: usize,
        text: String,
    },
    ThinkingStart {
        block: usize,
    },
    ThinkingDelta {
        block: usize,
        text: String,
    },
    ThinkingEnd {
        block: usize,
        text: String,
    },
    /// 模型开始吐出一个工具调用。此时参数还没收全，`name` 也可能还没到。
    ToolCallStart {
        block: usize,
        id: String,
        name: String,
    },
    /// 工具参数的**原始 JSON 片段**，只拼接、不解析。
    ToolCallDelta {
        block: usize,
        text: String,
    },
    /// 工具调用内容收完，`arguments` 是原样 JSON 文本。
    ///
    /// 注意它只表示**模型说完了要调什么**，不表示工具已经执行。真正执行仍然走
    /// `ToolCall` / `ToolConfirm` / `ToolResult` 这一组事件。
    ToolCallEnd {
        block: usize,
        id: String,
        name: String,
        arguments: String,
    },
    /// 正常结束，带上统计和服务商报告的停止原因
    Done {
        stats: GenStats,
        finish: FinishReason,
    },
    /// 出错结束（已生成的内容前端应保留）。
    ///
    /// `finish` 让界面能结构化地分辨「正常说完了」「被长度截断」「被内容审核
    /// 拦了」，而不是从错误文案里反解。流还没开始就失败时是 `Unknown`。
    Failed {
        message: String,
        finish: FinishReason,
    },

    // ── 深度AI：工具调用 ────────────────────────────────────
    //
    // 这五个只在深度AI 那条命令（`deep::commands::send_message_deep`）上出现，
    // 基础对话一个字都不会收到。放在同一个枚举里而不是另开一个，是因为它们在界面上
    // 走的是同一条消息流：`Started → Delta/Thinking/ToolCall… → Done`，分成两个
    // Channel 的话前端就得同时听两边、还要自己合并顺序。
    /// 模型要求调用一个工具。
    ///
    /// ⚠️ **在执行之前发。** 搜索可以跑十秒钟，这十秒里没有任何 `Delta`——不发这条，
    /// 界面看起来就是卡死了。它同时也是用户最想知道的那件事：「它正在读哪个文件」。
    ///
    /// `args` 是解析后的参数；模型给的原文不是合法 JSON 时这里是 `Null`（原文只留在
    /// 落库的轨迹里，界面对一份非法 JSON 没有可显示的东西）。
    ToolCall {
        id: String,
        name: String,
        args: serde_json::Value,
        /// 这次调用来自哪一类工具（深度AI 的本机工具 / 联网 / 图像和视频）。
        ///
        /// 基础对话那条路上可能只有联网工具或媒体工具，但它和深度那条共用同一个
        /// 事件枚举——前端要靠这个字段决定「深度AI 关着的时候这行要不要显示」。
        source: ToolSource,
    },
    /// **等用户点一下**：这个工具想动东西，把要动的东西原样摆给他看。
    ///
    /// 顺序是 `ToolCall → ToolConfirm → (ToolResult | ToolDenied)`。`ToolCall` 在前面
    /// 是必须的：确认框要挂在那一行工具调用上（「它想写报告.md —— 你允许吗」），
    /// 没有那一行的话，用户对着一个不引用任何东西的框点允许，事后回看也看不出
    /// 这一步是替哪次调用问的。
    ///
    /// `summary` 和 `preview` **就是**用户会看到的那两行（`deep::confirm::Ask`）。
    /// `preview` 是**逐字节**会落盘的那份内容——不是摘要，不许截断：截断的后果是
    /// 用户对着一份看不全的东西点了允许。一次写入的上限（64 KB）同时也是它能完整
    /// 显示的上限，两处是同一个数（`tools::limits::WRITE_BYTES`）。
    /// 例外是 `"edit"` 那一档（`kivai_edit_file`）：它是**替换成的新片段**，不是
    /// 整份文件——文件其余部分不动。
    ///
    /// 前端拿到它之后必须回一条 `confirm_tool(id, verdict)`；后端一直等着，超时或
    /// 中断都按「没允许」处理。
    ///
    /// `existing` 是**要覆盖的那个文件现在长什么样**（开头一段），新建时是 `null`。
    /// 它和 `preview` 是一对——一个是**要没的**，一个是**要来的**；只摆新的那份，
    /// 用户看的是一个没有上下文的新文件，判断不了这次覆盖到底动了什么。
    /// `"edit"` 那一档里它是**将被替换掉的旧片段原文**，`preview` 是新片段。
    ///
    /// 它同样**不许截断成摘要**（超长的部分由后端在文字里明说「还有多少没显示」，
    /// 见 `tools::fs_write::peek`）：截断的后果和 `preview` 那条一模一样。
    ///
    /// `kind` 是**哪一档动作**，界面照它决定标题、摆哪几块内容（`deep::confirm::AskKind::wire`）。
    /// 它是唯一的判据——`existing` 有值当然说明这是覆盖，但「有没有值」不该再被当成
    /// 第二个判据：两处判据就有对不上的一天，而那一天的症状是框长成「写一个新文件」
    /// 的样子、落盘时却盖掉一个文件。
    ///
    /// 九档是 `"create"` / `"overwrite"` / `"edit"` / `"run"` / `"mcp"` /
    /// `"shell"` / `"ui"` / `"extension"` / `"media"`（启动应用 2026-10-17 起不再
    /// 确认，所以没有 `launch` 那一档）。`edit` 那一档 `preview` 是**替换成的新片段**，
    /// `existing` 是**将被替换掉的旧片段**（都不是整份文件）；`run` 那一档 `preview` 是
    /// **逐字的命令行**（不是文件内容）；
    /// `shell` 那一档是**逐字的终端命令正文**（Git Bash 或 PowerShell）；`mcp` 那一档是
    /// **这次要发给外部服务器的参数**；`ui` 那一档是**目标窗口/控件条件和要输入的值/
    /// 按键**；`extension` 那一档是**扩展动作这次真正会执行的东西**；`media` 那一档
    /// 是**完整的生成提示词**（`summary` 里带接入点/模型/尺寸/时长）。媒体生成默认
    /// 弹框，但「完全权限」和「本轮全部允许」会和别的档一样跳过它（2026-10-31）。
    ///
    /// `can_grant` 是**「本轮都允许」那个按钮该不该画**，由后端算好（`Ask::grant`
    /// 有没有值）。界面照它画，所以画出来的按钮**一定**是点得动的——这一点不能
    /// 反过来交给前端从 `kind` 推：那样两处判据就有分家的一天，而那一天的症状是
    /// 「按钮在这儿、点了没用」，用户学到的会是「这个框可以无脑点允许」。
    ///
    /// `can_remember` 同理，管的是**「总是允许这个工具」**那个按钮（`Ask::persist`
    /// 有没有值）。本版只有 MCP 工具为 `true`：规则会写进 `mcp.json` 的
    /// `permissions.allow`，跨轮生效。
    ///
    /// 真正被记下来的那一份（一个类别、一个**程序名**、还是一条工具规则）留在
    /// 后端，不上线：前端只管画按钮，不参与算 key（`Ask::grant` / `Ask::persist`）。
    ToolConfirm {
        id: String,
        name: String,
        summary: String,
        preview: String,
        existing: Option<String>,
        kind: String,
        can_grant: bool,
        /// 「本轮都允许」那个按钮上的字（`Ask::grant` 里的 `RoundGrant::label`）。
        /// `can_grant` 为 false 时是 `None`。界面照它画，不按 `kind` 猜——
        /// 终端的「这个目录」、界面的「这个窗口」、MCP 的「这个工具」都不同。
        grant_label: Option<String>,
        can_remember: bool,
    },
    /// 一次工具调用执行完了。
    ///
    /// `summary` 是**摘要**不是全文：一次读文件可以有几十万字符，全推到界面上没有
    /// 意义。要全文的话去那一轮的 `role="tool"` 消息里看。
    ///
    /// `artifact` 只有产出了本地文件（视频/配音）时才有。它带的是**已经落盘、
    /// 已经校验过路径**的那一份，界面拿它在消息结果区画视频卡片、在工具行里放
    /// 试听。没有产物时这个字段不出现，老前端的线格式一个字都不变。
    ToolResult {
        id: String,
        ok: bool,
        summary: String,
        /// 工具**真正执行**的耗时，和落库的 `ToolTrace.duration_ms` 是同一个数。
        /// 不含等用户确认的时间。
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact: Option<MediaArtifact>,
        /// 这次调用登记到产出列表的文件/目录路径（`kivai_output` 成功时）。
        /// 界面拿它在工具行放「定位文件位置」图标，和 `artifact` 的定位入口同一个用途。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_path: Option<String>,
        /// 写工具这次改了什么的 unified diff，**只给界面看**。
        ///
        /// 不进模型请求。没有改动、或者不是写工具时这个字段不出现，老前端的
        /// 线格式一个字都不变。攒法和上限见 `tools::diff`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        /// 完整工具输出，**只给界面展开单步时看**，不进模型请求。
        /// 有 256 KB 上限（[`cap_tool_output`]）；超了置 `output_truncated`。
        /// 老前端不认识就忽略，线格式对没有输出的调用不变。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        output_truncated: bool,
    },
    /// 媒体工具的执行进度（视频轮询用）。
    ///
    /// 图像生成一般几十秒就结束，不发进度；视频可能好几分钟，没有这条界面会
    /// 看起来完全卡死。`progress` 是 0–100，**只知道「大概到哪了」时才给**，
    /// 不确定时传 `None`，界面只显示 `note`。
    ToolProgress {
        id: String,
        progress: Option<u32>,
        note: String,
    },
    /// 被策略层拒了：白名单之外、或者用户没允许这一步。
    ///
    /// **压根没执行过**，所以单独一个事件——界面上这要显示成「我没动它」，
    /// 和「执行了但失败」是两件不同的事。
    ToolDenied {
        id: String,
        name: String,
        reason: String,
    },
    /// 进入第几轮。第一轮是普通对话，所以**从第二轮才开始发**。
    ///
    /// 界面据此显示「第 2 轮」：工具跑起来之后，这是唯一能说明「它还在动、
    /// 而且是第几圈了」的东西。**没有总轮数**——循环不设上限，什么时候停由模型
    /// 自己决定（不再调工具＝说完了），或者用户按 Esc。
    ToolRound { index: usize },
}

/// 会话
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub title: String,
    /// 这条会话挂在哪个项目下。`None` = 未分组会话，仍然用设置里的全局工作目录。
    ///
    /// 这里只存 id，不存项目目录——目录在 `projects.path` 里现查。项目改了目录，
    /// 挂在它下面的会话跟着走，不会各自存一份过期路径。
    pub project_id: Option<String>,
    pub endpoint_id: Option<String>,
    pub model: Option<String>,
    /// 这条会话的思考档位。属于会话而不是接入点：模型是按会话选的，
    /// 同一个接入点下不同会话可以要不同的思考行为。
    pub thinking_level: ThinkingLevel,
    /// 用户置顶。只影响排序，不写 `updated_at`：置顶不是一次会话活动，
    /// 改时间戳会把它在日期分组里的位置也挪掉。
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 一个独立的子 Agent 定义。
///
/// 它只是**配置**，不是运行中的进程，也**不归属任何单个项目**：应用到哪些项目
/// 由 [`Subagent::project_ids`] 决定（存在 `subagent_projects` 里）。主对话
/// （深度AI 那一轮）通过 `spawn_subagent` 把它拉起来，每次运行都会冻结一份
/// 快照（见 `deep::supervisor`）；运行中改这里只影响下一次。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Subagent {
    pub id: String,
    /// 应用到哪些项目。空 = 定义保留，但任何项目都用不了。
    pub project_ids: Vec<String>,
    /// 全局唯一。主模型按这个名字派活。
    pub name: String,
    /// 长期职责。会原样进入子代理的 system prompt。
    pub purpose: String,
    /// 用哪个接入点/模型。两者要么都有、要么都没有（`None` = 继承调用方）。
    pub endpoint_id: Option<String>,
    pub model: Option<String>,
    /// 允许使用的工具名。运行时还要再过一遍「当前轮可用 ∩ 这里 − 禁止项」。
    pub tools: Vec<String>,
    /// 权限天花板：`read_only` / `default` / `full`。运行时取
    /// `min(当前轮档位, 这里)`，子 Agent 只能收窄、不能放大。
    pub mode_ceiling: String,
    /// 允不允许后台运行（不占父轮，完成后回灌）。
    pub background_ok: bool,
    /// 子代理要不要读项目说明（`KIVAI.md` / `AGENTS.md`）。
    /// 默认开；深度记忆和用户身份永远不注入。
    pub read_project_docs: bool,
    /// 关掉 = 主模型看不到它，但历史运行记录还在。
    pub enabled: bool,
    /// 随包内置的默认定义。只决定界面可改性与增删守卫，**不参与**运行时的
    /// 权限、工具或并发判据（和扩展系统的 `built_in` 同一条规矩）。
    pub built_in: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 新建 / 修改子 Agent 时前端提交的那一份。
///
/// 和 [`Subagent`] 分开：`id`、时间戳由后端管。`project_ids` 是**全量替换**：
/// 前端每次把完整的应用项目列表发回来，后端算差量落库。
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SubagentDraft {
    pub name: String,
    pub purpose: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    pub endpoint_id: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    pub mode_ceiling: String,
    #[serde(default)]
    pub background_ok: bool,
    #[serde(default = "default_true")]
    pub read_project_docs: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// 一次「压缩会话」的结果：较早的消息被折成这段摘要。
///
/// `upto_message_id` 是**水位线**：这条消息及其之前的消息不再原样回放，由
/// `summary` 代替；之后的照旧。水位线用消息 id 而不是下标——消息只会追加，
/// id 在库里不会漂。
///
/// `deep_on` 记的是压缩那一刻深度AI 总开关的状态。2026-10-28 之后它**不参与任何
/// 判据**：工作目录和本机工具都是基础功能，摘要里的文件内容在开关关着时同样合法，
/// 所以摘要一律可以注入、可以接着折。留着这个字段只为老库和界面能看出摘要是什么
/// 时候压的。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub session_id: String,
    pub summary: String,
    pub upto_message_id: String,
    pub upto_created_at: i64,
    /// 从会话开头到水位线一共有多少条消息（界面显示「以上 N 条」）。
    pub covered_count: i64,
    pub deep_on: bool,
    pub created_at: i64,
    /// 历史列：摘要里的结论以前会被导进日常记忆，这里记导入时间。
    ///
    /// 导入已在 2026-11-19 删除，新摘要恒为 `None`；老行保留，界面上的
    /// 「摘要是从哪段对话压出来的」还可能读它。日常记忆现在只由
    /// `organize_once` 从消息原文增量提炼。
    #[serde(default)]
    pub imported_at: Option<i64>,
    /// 水位线锚点那条消息所属工具链的游标：`Some(k)` = 该链 `seq < k` 的轮次已被
    /// 摘要覆盖，`seq >= k` 的剩余轮次在摘要边界处照常回放；`None` = 旧语义，
    /// 锚点及以前消息的所有工具轮次都算被覆盖。
    #[serde(default)]
    pub upto_tool_round_seq: Option<i64>,
}

/// 一次成功压缩在会话时间线上的可见边界。
///
/// 每次压缩（自动/溢出/手动）写一条、只追加不改写：界面据此在锚点消息下面画
/// 压缩分隔线，展开能看到**当时那份**摘要。`session_summaries` 仍然只存当前
/// 生效的摘要用于回放与预算；这份是给界面和历史看的，不参与任何上下文判据。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompactionBoundary {
    pub id: String,
    pub session_id: String,
    /// 切点所锚定的消息；分隔线画在这条消息下面。
    pub anchor_message_id: String,
    /// `Some(k)` = 只覆盖锚点消息名下前 `k` 轮工具调用（轮内压缩的切点）；
    /// `None` = 锚点消息整条及之前都在摘要里。
    pub anchor_tool_round_seq: Option<i64>,
    pub covered_count: i64,
    pub summary: String,
    /// `auto` / `overflow` / `manual` / `legacy`（旧库回填）。只用于记录和提示。
    pub source: String,
    pub created_at: i64,
}

/// 一张已经落库的图片的**元数据**（不含图片本身）。
///
/// 图片字节存 `message_images.data` / `thumb` 两个 BLOB；这里只带界面要显示的那点
/// 信息，所以 `list_messages` 可以一次把整个会话的图片元数据挂上，而不把几 MB 的
/// 图片塞进每一条消息的返回值。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageMeta {
    pub id: String,
    /// `"screenshot"` 或 `"file"`（落库时的来源，给界面显示用）。
    pub source: String,
    /// 「窗口「记事本」（pid 1234，1280×720）」这种一行说明。
    pub caption: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// 编码后的字节数。
    pub bytes: u64,
    pub created_at: i64,
}

/// 一条已经落库的**文本附件**的元数据（不含正文）。
///
/// 和 [`ImageMeta`] 同一个分工：`list_messages` 只挂这点信息给界面显示文件名/大小，
/// 正文留在 `message_files.content`，只有组装请求时（`turn::prepare`）才读。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileMeta {
    pub id: String,
    /// 用户添加时的文件名（`notes.txt`）。
    pub name: String,
    pub mime: String,
    /// 原文的字节数（截断前）。
    pub bytes: u64,
    /// 原文太长，只存了前面一部分。
    pub truncated: bool,
    pub created_at: i64,
}

/// 一条已经落库的**音频附件**的元数据（WAV）。
///
/// 文件在应用数据目录的 `attachment-audio/<id>.wav`；`list_messages` 只挂这点
/// 信息给界面显示文件名/时长，模型要用时走 `kivai_transcribe_audio`。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioMeta {
    pub id: String,
    /// 用户添加时的文件名（`meeting.wav`）。
    pub name: String,
    pub mime: String,
    /// WAV 文件字节数。
    pub bytes: u64,
    /// 音频时长（毫秒）。
    pub duration_ms: u64,
    pub created_at: i64,
}

/// 一轮助手回复的终态和总耗时。
///
/// 过程头部要显示「已完成，用时…」「已停止」「出错」：这些状态不能只在流式期间
/// 靠前端临时保存，重开界面后也得看得到。老消息没有这个字段，按正常完成处理。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TurnMeta {
    /// `done` / `stopped` / `failed`。
    pub status: String,
    /// 从这一轮开始到收尾的总耗时（毫秒），不是工具耗时之和。
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    /// 失败时的原始错误原文；只给人看，不进模型回放。
    #[serde(default)]
    pub error: Option<String>,
    /// 这一轮实际发起的模型请求数（含首轮和后续工具轮、收尾核对/自动验证）。
    /// 老消息没有这个字段；过程汇总行据此显示「N 轮」，没有就不显示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<u32>,
}

impl TurnMeta {
    pub fn done(elapsed_ms: u64) -> Self {
        Self {
            status: "done".into(),
            elapsed_ms: Some(elapsed_ms),
            error: None,
            rounds: None,
        }
    }

    pub fn stopped(elapsed_ms: u64) -> Self {
        Self {
            status: "stopped".into(),
            elapsed_ms: Some(elapsed_ms),
            error: None,
            rounds: None,
        }
    }

    pub fn failed(error: Option<String>, elapsed_ms: Option<u64>) -> Self {
        Self {
            status: "failed".into(),
            elapsed_ms,
            error,
            rounds: None,
        }
    }

    /// 记下这一轮实际发起的模型请求数；0（没发过请求）不落库。
    pub fn with_rounds(mut self, rounds: usize) -> Self {
        self.rounds = (rounds > 0).then(|| rounds as u32);
        self
    }
}

/// 系统转交通知的结构化摘要（`role = "subagent"` 的消息）。
///
/// 正文 `content` 仍然是给模型看的那一份；这里存给人看的字段，界面据此把通知
/// 渲染成一行可展开的过程事件，而不是把整段正文当卡片摆出来。老消息没有这个
/// 字段，界面按正文首行退化显示。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NoticeMeta {
    /// `subagent` / `relay_result` / `relay_question`
    pub kind: String,
    /// 子 Agent 名字或外部任务标题。
    pub title: String,
    /// `done` / `failed` / `cancelled` / `question`
    pub status: String,
    /// 子 Agent 这一趟的任务说明。
    pub task: Option<String>,
    /// 已格式化的用量行。
    pub usage: Option<String>,
    /// 长结果报告文件的相对路径。
    pub report_path: Option<String>,
    /// 长结果的短预览（保留换行）。
    pub preview: Option<String>,
    /// 短结果正文或外部任务详情。
    pub body: Option<String>,
    /// 失败原因（成功/取消时为空）。
    pub error: Option<String>,
}

/// 一条消息
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub session_id: String,
    pub role: String,
    pub content: String,
    /// 生成这条回复的模型名（只有助手消息有）。
    ///
    /// 会话自己记的 `model` 只是「最近一次用的」，用户中途换模型时它会被覆盖；
    /// 界面要显示「这条是谁答的」就必须按消息各记一份。老库补出来的是 NULL，
    /// 界面不显示，而不是拿当前会话的模型冒充。
    #[serde(default)]
    pub model: Option<String>,
    /// 生成这条回复的接入点名称（只有助手消息有）。
    ///
    /// 和 `model` 一样按消息记一份快照：用户中途换过接入点时，会话上的
    /// `endpoint_id` 已经指向新的那个，拿它反查会把历史回答标错。老库补出来
    /// 的是 NULL，界面只显示模型名，不拿会话当前的接入点冒充。
    #[serde(default)]
    pub endpoint_label: Option<String>,
    /// 生成这条回复的模型**显示名**（只有助手消息有）。
    ///
    /// 目录里的显示名可以随时改，历史回答按消息记一份快照，避免改名后把
    /// 过去的回答标成另一个名字。目录里没填显示名时存的是模型 ID；老库
    /// 补出来的是 NULL，界面退回显示 `model`。
    #[serde(default)]
    pub model_label: Option<String>,
    /// 这一轮的推理过程（思维链），没有就是 None。
    ///
    /// 单独存一列、且**不**进对话历史：它是给人回头看的，回放给模型既浪费上下文
    /// 也容易把模型带偏。界面上默认折叠成一行。
    pub thinking: Option<String>,
    pub stats: Option<GenStats>,
    /// 这一轮的工具调用轨迹，没有就是 None。
    ///
    /// 落库是为了**用户能回头看**「它到底读了哪些文件」——只在内存里显示的话，
    /// 刷新一下就没了，而这恰恰是深度AI 最需要交代的一件事。
    ///
    /// 只存摘要不存全文：一次读文件的结果可以有几万字符，全存进来数据库会迅速
    /// 胀大，而界面上要看的从来只是「读的哪个、成了没有、花了多久」。
    /// 要全文的话，工具结果那条 `role="tool"` 的消息在这一轮的上下文里就已经有了。
    pub tools: Option<Vec<ToolTrace>>,
    /// 这一条助手消息内部的有序内容块，没有就是 None（老消息）。
    ///
    /// 新消息用它按「先说 → 调工具 → 再说」的真实顺序渲染；老消息没有这个字段，
    /// 界面退回旧的「思考 → 工具 → 正文」布局——老数据只有三份独立字段，交错
    /// 顺序已经还原不出来。
    #[serde(default)]
    pub segments: Option<Vec<MessageSegment>>,
    /// 这一轮的过程终态和总耗时。老消息没有这个字段，界面按正常完成处理。
    #[serde(default)]
    pub turn_meta: Option<TurnMeta>,
    /// 系统转交通知的结构化摘要（只给界面展示；老消息为 None）。
    #[serde(default)]
    pub notice: Option<NoticeMeta>,
    /// 这一轮工具取回来的图片（截图 / 读图片文件），没有就是空。
    ///
    /// 挂在这条**助手消息**上，不是工具轨迹上：工具执行时助手消息 id 还没生成，
    /// 所以图片先攒在一轮的结果里，落库时再统一挂到最终那条回答上（见
    /// `turn::save_assistant`）。界面上它显示在工具轨迹和正文之间，顺序和实际
    /// 「先看 → 再说」一致。
    #[serde(default)]
    pub images: Vec<ImageMeta>,
    /// 用户随这条消息添加的文本附件（元数据）。只有用户消息会有。
    #[serde(default)]
    pub files: Vec<FileMeta>,
    /// 用户随这条消息添加的音频附件（元数据）。只有用户消息会有。
    #[serde(default)]
    pub audios: Vec<AudioMeta>,
    pub created_at: i64,
}

/// 一件产出是什么。
///
/// 产出 = 模型**显式登记**的、给用户留下的成果（文件或目录），不是工具轨迹。
/// 只有两种：一段纯文字不算产出——它本来就在助手消息里。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputKind {
    File,
    Dir,
}

impl OutputKind {
    pub fn wire(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "file" => Some(Self::File),
            "dir" => Some(Self::Dir),
            _ => None,
        }
    }
}

/// 一件产出。
///
/// 全局一张表（不按会话隔离）：同一个文件在哪个会话里被做出来，记在
/// `session_id`；列表显示时可以带上会话标题。用户后来删了文件，行也不删——
/// 界面按磁盘现状标「文件已不在」。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    pub id: String,
    pub session_id: String,
    /// 产出它的那条助手消息。空 = 那一轮没有落库里（空正文）或者消息后来被清了。
    pub message_id: Option<String>,
    pub kind: OutputKind,
    /// 短标题，界面上显示的就是它。
    pub title: String,
    /// 一句简单介绍，可选。
    pub summary: Option<String>,
    /// 规范化后的绝对路径。目录也是绝对路径。
    pub path: String,
    /// 小写路径，仅用于全局去重（Windows 路径大小写不敏感）。
    pub path_key: String,
    pub created_at: i64,
}

/// 一次工具调用走完的结局。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToolOutcome {
    /// 执行了，拿到结果
    Ok,
    /// 执行了，但失败了（参数不是合法 JSON、文件不存在、路径越界…）
    Failed,
    /// 压根没执行：开关关着、被白名单拦下、或者工具要求确认而确认还不存在
    Denied,
}

/// 工具来自哪一层。**它不是「哪个命令发的」**——两条命令都可能带联网工具。
///
/// 落库和记忆抽取按它分：联网看过的东西不属于「用户的电脑」，网址不该被当成
/// 「工具碰过的路径」标进长期记忆。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToolSource {
    /// 深度AI 的本机工具（文件 / 命令 / 窗口 / MCP / 扩展动作…）。
    #[default]
    Deep,
    /// 联网（搜索、抓取网页）。基础对话里也会出现。
    Web,
    /// 图像 / 视频 / 配音生成。基础对话和深度AI 里都会出现；它不是本机工具，
    /// 不碰工作目录，也不能把生成的图当成「模型看过的本机内容」标进长期记忆。
    Media,
}

/// 媒体工具产出的本地文件。
///
/// **定义在 `domain` 而不是 `tools`**：它是事件和落库轨迹的一部分，而 `domain`
/// 不能反过来依赖 `tools`。路径是工具自己写下的绝对路径；界面点「打开」时会再
/// 走一遍 `open_media` 的校验，不能只信这个字符串。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MediaArtifact {
    pub kind: MediaKind,
    /// 绝对路径。
    pub path: String,
    /// 给按钮用的短标签，比如「打开视频」里的「视频」。
    pub label: String,
    /// 文件在不在用户指定的目录里。`true` = 产出，不跟着会话删。
    /// 老轨迹里没有这一列，反序列化时按 `false`（默认目录，跟会话走）。
    #[serde(default)]
    pub external: bool,
    /// 产出登记用的标题（只有 `external` 时有）。
    #[serde(default)]
    pub title: Option<String>,
    /// 模型显式标注的「交付物」。
    ///
    /// 新一轮里 `deliver: true` 的媒体工具产物会同时登记进产出系统，消息结果区
    /// 渲染产出记录；这里保留给正在流式的那一轮和旧轨迹兼容：
    /// `false` = 明确的中间产物，不显示；老轨迹没有这一列（反序列化为 `false`，
    /// 前端按 `undefined` 区分旧 schema 并沿用旧渲染）。图片目前恒为 `true`
    /// （生成即显示，走 `message_images`）。
    #[serde(default)]
    pub deliver: bool,
}

/// 会落成文件的媒体产物。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Video,
    /// 配音（TTS）生成的音频文件。
    Speech,
    /// 图像模型生成的图片。图片本身走 `message_images` 内联显示；这里的
    /// artifact 只用来给工具行提供「定位文件位置」的路径。
    Image,
}

/// 一次工具调用的轨迹。落进 `messages.tools_json`。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolTrace {
    /// 对应 `ToolCall::id`，用来把轨迹和事件流里那一条对上
    pub id: String,
    pub name: String,
    /// **原样**的参数文本。哪怕它不是合法 JSON 也照存——那正是要留痕的情况。
    pub arguments: String,
    pub outcome: ToolOutcome,
    /// 结果或错误的**摘要**，不是全文（理由见 `Message::tools`）
    pub summary: String,
    /// 这次调用**真正执行**用了多久（毫秒）。
    ///
    /// **不含**等用户点确认的那一段：把框摆在屏幕上去接杯水，回来后这一栏
    /// 不该多出那几分钟。没执行的调用（被拒、查不到工具）是 0。
    /// 会话统计里的「工具调用用时」就是把这些数加起来（`SessionStats.tsx`）。
    pub duration_ms: u64,
    /// 老数据里没有这个字段，`default` 让它们照旧解成 `Deep`（本功能之前的轨迹
    /// 全部来自深度AI，这个默认值就是事实）。
    #[serde(default)]
    pub source: ToolSource,
    /// 这次调用产出的本地文件（目前只有视频）。
    ///
    /// 老库里的 `tools_json` 没有这个字段；`default` 让它们照常反序列化，
    /// 没有产物时也不写进 JSON——轨迹的线格式对旧数据完全不变。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<MediaArtifact>,
    /// 这次调用登记到产出列表的文件/目录路径（`kivai_output` 成功时）。
    ///
    /// 和 `artifact` 同一个用途：给工具行提供「定位文件位置」的路径。产出可能是
    /// 任意类型的文件或目录，不能塞进 [`MediaArtifact`]，所以单独一列；老库数据里
    /// 没有这个字段，`default` 让它们照常反序列化，没有时也不写进 JSON。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    /// 这次调用改出的 unified diff。**只给人看**，不进模型请求。
    ///
    /// 老库里的 `tools_json` 没有这个字段；`default` 让它们照常反序列化，
    /// 没有 diff 时也不写进 JSON——旧轨迹的线格式完全不变。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

/// 记忆的层。**这是整个分层设计里唯一的枚举**——别的都跟着它走。
///
/// - `Daily`：会话结束后自动抽出来的「关于用户和用户最近在做的事」。判据是
///   「下次聊天可能用得上」，不要求长期稳定；只增不减地攒，由月度清理收口。
/// - `Deep`：梦境从日常记忆里沉淀出来的那层，不随时间变化的核心数据。
///   梦境是唯一会改它的人。
///
/// 用 enum 而不是裸字符串，是为了让「梦境只改深度记忆」这条规则在类型上就成立
/// ——`dream` 那边的函数签名收 `Tier::Deep`，想改日常记忆得先改签名。
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Daily,
    Deep,
}

impl Tier {
    pub fn as_db(self) -> &'static str {
        match self {
            Tier::Daily => "daily",
            Tier::Deep => "deep",
        }
    }

    /// 认不出来的值一律当日常记忆。
    ///
    /// 往**保守**那边倒：日常记忆是能被清理掉的那层，而深度记忆是硬删不可逆的。
    /// 万一以后加了第三层（或者手工改坏了库），把一行陌生数据当成日常记忆，
    /// 最坏是被月度清理删掉一条；当成深度记忆，最坏是梦境的合并把它搅没。
    pub fn from_db(s: &str) -> Self {
        match s {
            "deep" => Tier::Deep,
            _ => Tier::Daily,
        }
    }
}

/// 日常记忆上的显式操作标记。
///
/// 这是**唯一**的深度层写入入口：`add` 表示模型判断这是一条新的核心事实；
/// `update` / `delete` / `dedupe` 表示模型在召回上下文里对某条深度条目做了
/// 明确改动，必须带 `mark_target_id`。没有标记的日常记忆照旧走批量 ETL 沉淀
/// 成 chunk，永远不会被批量聚成 fact。
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum MemoryMark {
    /// 新事实：进深度层成为 fact。唯一不需要目标 id 的操作。
    Add,
    /// 用户更正/改口：替换目标深度条目（fact 原地、chunk 走 C1）。
    Update,
    /// 用户要求删除：硬删目标深度条目。
    Delete,
    /// 同一件事重复出现：给目标加支持度、刷新证据时间，正文不动。
    Dedupe,
    /// 把一条 chunk 晋升成 fact：target 是要被取代的 chunk，可选的
    /// `fact_target` 是同槽位的已有事实。它排在其它操作之后单独处理，
    /// 因为一次晋升要同时写 fact、取代 chunk、搬关联，属于跨条目的原子操作。
    Promote,
}

/// 抽取时模型指出的一条关联目标：深度条目 id + 当时的正文快照。
///
/// 它先以 JSON 存在承运那条日常行的 `mark_relations` 里；flush 时在同一个事务内
/// 再核对一次「目标还在、还是 active、正文没变」，才落成 `memory_relations` 的边。
/// 快照对不上就只跳过这条边，绝不因此放弃主操作。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RelationTarget {
    pub id: String,
    pub snapshot: String,
}

impl MemoryMark {
    pub fn as_db(self) -> &'static str {
        match self {
            MemoryMark::Add => "add",
            MemoryMark::Update => "update",
            MemoryMark::Delete => "delete",
            MemoryMark::Dedupe => "dedupe",
            MemoryMark::Promote => "promote",
        }
    }

    /// 认不出来的标记一律当「没有标记」：不让一条写坏的库行触发不可逆的深度
    /// 删除或覆盖。它之后会被当成普通日常记忆沉淀成 chunk，内容不会丢。
    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "add" => Some(MemoryMark::Add),
            "update" => Some(MemoryMark::Update),
            "delete" => Some(MemoryMark::Delete),
            "dedupe" => Some(MemoryMark::Dedupe),
            "promote" => Some(MemoryMark::Promote),
            _ => None,
        }
    }
}

/// 深度记忆的两种形态。
///
/// `fact` 只由抽取模型打 `add` 标记产生（或由已有 fact 合并而来）；批量 ETL
/// 永远只沉淀 chunk。模型判断的是「这件事是否非显而易见、是否长期有效」，
/// 不再用支持度/跨会话数这类统计量代替判断。
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    /// 核心事实：从多条日常记忆里沉淀出来的稳定结论，不按时间遗忘。
    Fact,
    /// 可召回片段：单条日常记忆的向量化版本，按相关度召回，低支持度会被遗忘。
    Chunk,
}

impl MemoryKind {
    pub fn as_db(self) -> &'static str {
        match self {
            MemoryKind::Fact => "fact",
            MemoryKind::Chunk => "chunk",
        }
    }

    /// 认不出来的一律当 `chunk`。这是**保守**的一侧：chunk 会按时间遗忘，
    /// 把一条陌生数据当成 fact 会让它永远留在库里、永远参与召回。
    pub fn from_db(s: &str) -> Self {
        match s {
            "fact" => MemoryKind::Fact,
            _ => MemoryKind::Chunk,
        }
    }
}

/// 记忆在召回/维护里的状态。
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum MemoryStatus {
    /// 正常参与召回。
    Active,
    /// 被淘汰，不再召回；宽限期过后硬删。
    Archived,
    /// 被新条目取代（矛盾更新），不再召回；宽限期过后硬删。
    Superseded,
}

impl MemoryStatus {
    pub fn as_db(self) -> &'static str {
        match self {
            MemoryStatus::Active => "active",
            MemoryStatus::Archived => "archived",
            MemoryStatus::Superseded => "superseded",
        }
    }

    /// 认不出来的一律当 `archived`：状态未知的行不该再参与召回。
    pub fn from_db(s: &str) -> Self {
        match s {
            "active" => MemoryStatus::Active,
            "superseded" => MemoryStatus::Superseded,
            _ => MemoryStatus::Archived,
        }
    }
}

/// 一条记忆
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub id: String,
    pub content: String,
    pub source_session_id: Option<String>,
    /// 这条记忆是从哪条消息抽出来的（记忆面板上的「跳到来源消息」用）。
    ///
    /// 抽取看的是最近一整段对话，模型并不知道「这句话出自第几条」，所以这里存的是
    /// **抽取那一刻会话里最近的一条用户消息**——也就是触发这一轮的那句提问
    /// （没有用户消息才退回最后一条消息）。
    /// 它不是精确出处，但能把用户带到「它是什么时候被记住的」附近。
    ///
    /// 老库升级时按时间反推一次（见 `db::backfill_source_message`）；推不出来的
    /// （消息被清空、来源会话已删）保持 NULL，面板上那个按钮仍然能打开来源会话。
    #[serde(default)]
    pub source_message_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// 日常记忆还是深度记忆
    pub tier: Tier,
    /// 这条记忆的形态（fact / chunk）。
    ///
    /// 深度层直接决定它怎么被召回、活多久；日常层这一列是**做梦的归属标签**：
    /// 模型标过 `add` 的事实行是 `Fact`，其余经历是 `Chunk`，ETL 按它分开聚簇。
    pub kind: MemoryKind,
    /// 召回状态。日常记忆固定 `active`。
    pub status: MemoryStatus,
    /// 这条日常记忆是什么时候被做梦处理过的。**为空 = 还没处理**。
    ///
    /// 它是「清理能不能删」的唯一判据：没处理过的日常记忆无论多老都留着，
    /// 先让做梦把它沉淀进深度层，再允许按保留期删除。
    pub promoted_at: Option<i64>,
    /// 最近一次被召回的时间 / 次数，只用于判断 chunk 该不该遗忘。
    pub last_recalled_at: Option<i64>,
    /// 最近一次获得**新证据**的时间：日常记忆被合并进来、更正传播进来。
    ///
    /// 去重合并不会写这一列（只取两条里更晚的那个），所以合并不会给记忆续命。
    /// 热/冷/寿命的锚点是 `max(last_recalled_at, last_evidence_at, created_at)`，
    /// 数据库里对应生成列 `last_active_at`。
    pub last_evidence_at: Option<i64>,
    pub recall_count: i64,
    /// 支持度：这条结论背后有多少条去重后的日常记忆 / 独立信号。
    pub support_count: i64,
    /// 被哪条新记忆取代（`status = superseded` 时有值）。
    pub superseded_by: Option<String>,
    /// 向量和当前 embedding 模型不一致，需要重算。
    pub embedding_stale: bool,
    /// 来自压缩摘要（不是直接从对话抽出来的原子事实）。
    pub from_summary: bool,
    /// 用户更正过、还没传播到深度记忆。
    pub correction_pending: bool,
    /// 被重复抽到过几次。梦境的**确定性信号之一**（见 `deep::dream`）
    pub hits: i64,
    /// 来自几个不同会话。第二个确定性信号
    pub source_sessions: i64,
    /// 用户**当场纠正过**这条（「不对，我是干这个的」）。见 `memory::EXTRACT_PROMPT`
    /// 里那段更正的说明。
    ///
    /// 注入时它有个分量：更正过的那条要**压过**长期记忆里同一条的旧说法。不做这件事
    /// 的话，用户亲眼看着 AI 认错、也亲口纠正了，下一轮它还是照着长期记忆里那条错的
    /// 说——更正等于没生效。
    pub corrected: bool,
    /// 这条记忆是从**工具看过的东西**里来的（提到了工具真碰过的路径或文件名）。
    ///
    /// 记它是因为来源不同：这条不是用户自己说的，是从工具看过的东西里学来的。
    /// 2026-10-28 之后本机工具属于基础功能，这类记忆照常注入（不再随深度AI 开关
    /// 封存）；界面上的「来自工具」标记仍然有用，用户得看得出它从哪儿来。
    ///
    /// 判据在 `memory::tool_touched_tokens`：**内容里提到了工具碰过的东西**。标记是
    /// **来源**、不是内容属性，所以只增不减（用户把那条改了一遍，它也还是从那儿来的）。
    pub from_tools: bool,
}

/// 一个已经保存的 embedding 接入点（给界面看的形状，不含明文 Key）。
///
/// 和 `Endpoint` 分开：聊天接入点没有 `model` 列（模型按会话选），而 embedding
/// 的模型必须跟着接入点走——向量维度和模型绑定，换模型就得整套重算。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddingEndpoint {
    pub id: String,
    pub kind: EndpointKind,
    pub label: String,
    pub base_url: String,
    pub protocol: Protocol,
    pub model: String,
    /// 向量维度。保存时探出来；0 = 还不知道（保存前不会入库）。
    pub dim: u32,
    pub has_api_key: bool,
}

/// 记忆系统的运行状态，给深度设置里那一行状态看。
///
/// 用户要求的「为什么还没跑」必须看见：pending 多少、回填进行到哪、最后一次
/// embedding 错在哪。这些在界面上不显示的话，用户只能看到「它怎么不记得」。
#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct MemoryStatusInfo {
    /// 还没被做梦处理过的日常记忆条数。
    pub pending_daily: usize,
    /// 已经收下、等深度流程处理的深度操作条数（带标记的日常行）。
    ///
    /// 和 `pending_daily` 分开：这些行走 flush，不进批量 ETL，面板上也不显示。
    pub queued_deep_ops: usize,
    /// 其中**升级前就存在**、要等用户点「开始回填」才处理的那部分。
    pub backfill_pending: usize,
    /// 深度记忆总条数 / 还在参与召回的条数。
    pub deep_total: usize,
    pub deep_active: usize,
    /// 是否处于存量回填模式。
    pub backfill_running: bool,
    pub backfill_started_at: Option<i64>,
    pub embedding_configured: bool,
    /// 实际会用内置模型吗（显式选了内置，或一条接入点都没配时的兜底）。
    /// 没配置但内置可用时它为 `true`——界面据此显示「当前：内置」而不是「没配置」。
    pub embedding_builtin: bool,
    /// 随包的内置模型文件在不在（和「当前是否在用」是两件事：配了云端接入点
    /// 时 `embedding_builtin` 为 false，但内置模型仍可能可用，用户随时能切回来）。
    pub embedding_builtin_available: bool,
    pub embedding_label: Option<String>,
    pub embedding_model: Option<String>,
    pub embedding_dim: u32,
    /// 最后一次 embedding 失败的原因（成功时为空）。
    pub last_error: Option<String>,
    pub last_dream_success_at: Option<i64>,
    pub last_maintenance_at: Option<i64>,
}

/// 一次日常记忆清理的结果。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CleanupDigest {
    /// 这次是**真的清了**，还是只是「还没到日子」。
    ///
    /// 界面上必须有这个区分：没到日子是常态（一个月才轮到一次），
    /// 把它和「清了 0 条」显示成同一句话的话，用户会以为清理坏了。
    pub ran: bool,
    /// 删了几条
    pub deleted: usize,
    /// 这次检查后留下来的有几条（没处理过的、没到期的；见 `memory::cleanup_daily_once`）
    pub kept: usize,
    /// 判龄的那条线：`updated_at` 早于它就到期
    pub cutoff: i64,
    /// 这次清理用的保留档位（7 / 15 / 60 天）。界面文案按它生成。
    #[serde(default)]
    pub retention_days: i64,
    /// 被删的前几条内容。**硬删没有回收站**，这是唯一能回头看删了什么的地方
    pub samples: Vec<String>,
    pub at: i64,
    /// 没跑或出错的原因。**绝不静默**
    pub note: Option<String>,
}

/// 一次做梦的一个阶段。
///
/// `phase` 是字符串而不是枚举，因为它纯粹是日志的分类标签：认不出来的值
/// **原样显示**比吞掉好——日志的全部价值就是事后能看懂它干了什么，
/// 而一条「未知阶段，但明细里有 3 条被合并」的记录仍然有用。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Dream {
    pub id: String,
    pub run_at: i64,
    /// 目前有 `"etl"`（日常沉淀进深度层）、`"manual"`（面板手动编辑同步进
    /// chunk）、`"maintenance"`（合并/归档深度记忆）和 `"flush"`（模型打的操作
    /// 标记，含新增/更新/去重/硬删）四种；老日志里的 `"promote"` / `"prune"`
    /// 仍然读得出来，只是不再产生。
    pub phase: String,
    pub detail: DreamDetail,
}

/// 一次做梦干了什么。**这就是深度记忆的全部保障**（不留回收站、不能回滚）。
///
/// 几个字段分开放，是因为它们对应几件用户会分别在意的事：多了什么、深度那层少了
/// 什么、哪些处理没落地、有没有出错。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct DreamDetail {
    /// 新写进/合并进深度记忆的内容（面板手动同步替换的正文也记在这里）
    pub added: Vec<String>,
    /// 维护阶段：从深度记忆里淘汰/归档掉的原文（**不可逆**）
    pub dropped: Vec<String>,
    /// 计划里有、但**没能落地**的。比如一簇日常在加工过程中被用户改动了，这一簇
    /// 整笔回滚、下次重试；这里记一笔，免得「说了要做、其实没做」没人发现。
    ///
    /// **这条最该被看见**——而深度记忆这一层在界面上不给看（用户 2026-10-16 定的），
    /// 不写进这里就等于没发生过。
    pub ignored: Vec<String>,
    /// 出错原因。出现它的时候上面几样可能是空的——**失败要看得见**
    pub error: Option<String>,
}

/// 记忆整理的结果，用来在面板上给一句「上次整理怎么样」的交代。
///
/// 这一块是刻意做的：用户选了「用当前会话模型抽取」，而本地小模型跑这种
/// 结构化提炼容易失败。失败必须让人看得见，否则用户只会觉得「它怎么没记住」。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDigest {
    /// 这次整理新增了几条
    pub added: usize,
    /// 这次整理**更正**了几条（用户当场纠正、原地改掉了旧内容）。
    ///
    /// `serde(default)` 的理由和下面 `note` 那条一样：这是后加的字段，老库里存的
    /// digest JSON 没有这个键，少了它整条会反序列化失败——而 `load_digest` 把失败
    /// 当「没有记录」，界面上就变成「还没有整理过记忆」，一次升级把旧账抹掉。
    #[serde(default)]
    pub corrected: usize,
    /// 什么时候整理的
    pub at: i64,
    /// 失败原因；成功时为 None
    pub error: Option<String>,
    /// 这次整理里**被拦下**的东西。`None` = 没有异常。
    ///
    /// 目前有四种：模型把提示词里的示例原样抄了回来（见
    /// `memory::EXAMPLE_CANDIDATES`）、模型的输出压根解析不出 JSON
    /// （`memory::Extracted::unparsable`）、有候选因为超长被丢掉
    /// （`memory::Extracted::dropped_overlong`）、以及这一轮**跳过了整理**
    /// （被中断/出错/正文里有编造的工具痕迹，见 `commands::record_organize_skipped`）。
    /// 前三种是「这一轮没读成」，最后一种是「这一轮没跑」——都不是记忆。
    ///
    /// **绝不静默**：它说明这条链路上模型在跑偏，而用户看到的现象只会是「它怎么
    /// 什么都没记住」——和「这段对话确实没什么可记的」长得一模一样。这一栏就是为了
    /// 让这两种情形在界面上分得开。
    ///
    /// `serde(default)` 是给**已经存在的**库里的旧 digest 用的：那一行 JSON 里没有
    /// 这个键，少了它整条会反序列化失败，而 `load_digest` 把失败当成「没有记录」
    /// （`.ok()`），界面上就变成「还没有整理过记忆」——一次升级把旧账抹掉。
    #[serde(default)]
    pub note: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `endpoints.protocol` 是 TEXT，老库里只有 ollama/openai。新值必须能原样
    /// 存回去，未知值（老版本写坏的/以后删掉的）仍按 OpenAI 兼容处理，不能报错。
    #[test]
    fn protocol_roundtrips_anthropic() {
        assert_eq!(Protocol::Anthropic.as_str(), "anthropic");
        assert_eq!(Protocol::from_str("anthropic"), Protocol::Anthropic);
        assert_eq!(Protocol::from_str("ollama"), Protocol::Ollama);
        assert_eq!(Protocol::from_str("openai"), Protocol::OpenAi);
        assert_eq!(Protocol::from_str("something-new"), Protocol::OpenAi);
        assert_eq!(Protocol::Anthropic.label(), "Anthropic Messages");
    }

    /// Responses 的拼写是连字符；`rename_all = "lowercase"` 会拼错，且
    /// `from_str` 漏掉它会让数据库里的接入点静默降级。
    #[test]
    fn protocol_roundtrips_openai_responses() {
        assert_eq!(Protocol::OpenAiResponses.as_str(), "openai-responses");
        assert_eq!(
            Protocol::from_str("openai-responses"),
            Protocol::OpenAiResponses
        );
        assert_eq!(Protocol::OpenAiResponses.label(), "OpenAI Responses");
        let json = serde_json::to_string(&Protocol::OpenAiResponses).unwrap();
        assert_eq!(json, "\"openai-responses\"");
        let back: Protocol = serde_json::from_str("\"openai-responses\"").unwrap();
        assert_eq!(back, Protocol::OpenAiResponses);
    }

    /// 给 `ChatMessage` 加 tool 字段**不能**改变不带工具时的请求体形状。
    ///
    /// 这条测的是整个「加字段」动作为什么安全：`messages` 是直接 serde 进请求体的
    /// （`provider::openai` 和 `provider::ollama` 都写 `"messages": req.messages`），
    /// 所以多出一个键就等于**所有现存请求的形状都变了**——基础对话也会跟着变，
    /// 而它本来一个字都不该受影响。挡住这件事的只有 `skip_serializing_if`。
    ///
    /// 断言用整串相等而不是「没有 tool_calls 键」：后者漏得掉，前者漏不掉。
    #[test]
    fn tool_fields_do_not_leak_into_the_wire_shape() {
        let m = ChatMessage::user("你好");
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"role":"user","content":"你好"}"#, "实际：{s}");

        let m = ChatMessage::system("你是助手。");
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"role":"system","content":"你是助手。"}"#, "实际：{s}");

        // 反过来：老数据（没有这两个键）必须还能解回来，否则任何一处存过的
        // 对话 JSON 都会读不动。
        let m: ChatMessage = serde_json::from_str(r#"{"role":"assistant","content":"好"}"#).unwrap();
        assert!(m.tool_calls.is_none() && m.tool_call_id.is_none());
    }

    /// 有工具调用时的序列化形状是**存储形状**，不是请求体形状。
    ///
    /// 锁住它有两个用处：一是让「两家协议要的形状不一样」这件事在代码里看得见
    /// （谁会不先去读 `ChatMessage::tool_calls` 上的注释呢），二是以后真要改存储
    /// 格式时，这行断言会拦一下。
    #[test]
    fn tool_calls_serialize_as_the_storage_shape() {
        let m = ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                name: "kivai_read_file".into(),
                // 故意的：原样保留，哪怕它不是合法 JSON（模型吐坏参数是常态）
                arguments: "{\"path\": \"E:\\\\tmp\\\\a.txt\"}".into(),
            }]),
            tool_call_id: None,
            thinking: None,
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["tool_calls"][0]["name"], "kivai_read_file");
        // 是 JSON **文本**，不是对象 —— OpenAI 那边正好要文本，Ollama 那边要
        // 自己 parse 成对象，所以两边都不该直接用它。
        assert!(v["tool_calls"][0]["arguments"].is_string());
        // 没用的那个字段不该出现
        assert!(v.get("tool_call_id").is_none());

        // 工具结果那条消息走的是另一个方向
        let m = ChatMessage {
            role: "tool".into(),
            content: "文件内容…".into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            thinking: None,
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["tool_call_id"], "call_1");
        assert!(v.get("tool_calls").is_none());
    }

    /// `ToolSpec` 是**协议中立的声明**，没有 `type: "function"` 那层包装——
    /// 包装是拼请求体时的事（`provider::tools_json`，两家共用）。
    ///
    /// 这条断言的方向容易记反：不是在说「请求体里该是裸的」，而是在说
    /// 「裸的这份不能直接当请求体用」。
    #[test]
    fn tool_spec_is_the_plain_declaration() {
        let s = ToolSpec {
            name: "kivai_list_dir".into(),
            description: "列出一个目录里的文件".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
            }),
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["name"], "kivai_list_dir");
        assert_eq!(v["parameters"]["type"], "object");
        assert!(v.get("type").is_none(), "包装不在这里，在 tools_json");
        assert!(v.get("function").is_none());

        // 而真正进请求体的形状是包过的
        let wired = crate::provider::tools_json(std::slice::from_ref(&s));
        assert_eq!(wired[0]["type"], "function");
        assert_eq!(wired[0]["function"]["name"], "kivai_list_dir");
    }

    /// 深度AI 五个事件的线上形状。
    ///
    /// 这条是 `src/types.ts` 那份 TS 镜像的**唯一依据**：那边写错了 `tsc` 也看不出来
    /// （结构类型 + 联合类型的 tag 全是字符串字面量，名字对不上就是永远匹配不到，
    /// 而匹配不到的后果是界面静默地少一块）。所以在这里把字段名钉死，
    /// 改 Rust 侧时这条会红，改 TS 侧时就照着它抄。
    #[test]
    fn deep_tool_events_have_the_documented_wire_shape() {
        let cases = [
            // 发送前的等待状态（自动压缩）。空串是「清除」，两边都要能解。
            (
                StreamEvent::Status {
                    text: "正在整理较早的对话…".into(),
                },
                serde_json::json!({
                    "event": "status",
                    "data": { "text": "正在整理较早的对话…" },
                }),
            ),
            (
                StreamEvent::ToolCall {
                    id: "call_1".into(),
                    name: "kivai_read_file".into(),
                    args: serde_json::json!({ "path": "a.txt" }),
                    source: ToolSource::Deep,
                },
                serde_json::json!({
                    "event": "toolCall",
                    "data": { "id": "call_1", "name": "kivai_read_file",
                              "args": { "path": "a.txt" }, "source": "deep" },
                }),
            ),
            // 确认框那一条：`summary` 和 `preview` 就是用户会看到的两行字。
            // 换行必须原样带过去（`\n` 而不是转义过的两个字），前端拿它当 `pre` 显示。
            (
                StreamEvent::ToolConfirm {
                    id: "call_3".into(),
                    name: "kivai_write_file".into(),
                    summary: "新建文件：E:\\x\\报告.md（12 B，2 行）".into(),
                    preview: "# 报告\n".into(),
                    existing: None,
                    kind: "create".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许所有文件改动".into()),
                    can_remember: false,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_3", "name": "kivai_write_file",
                              "summary": "新建文件：E:\\x\\报告.md（12 B，2 行）",
                              "preview": "# 报告\n", "existing": null,
                              "kind": "create", "canGrant": true, "grantLabel": "本轮都允许所有文件改动", "canRemember": false },
                }),
            ),
            // 覆盖那一档：`kind` 换一档、多一项旧内容。**三个内容字段都要钉死**——
            // 前端照 `kind` 决定标题和「要不要摆旧的那份」；它拼错一个字母的话界面
            // 认不出这一档（落回默认的标题），而 `existing` 拼错的话旧内容永远是
            // null，于是用户是在看不见被改掉什么的情况下点的允许。
            (
                StreamEvent::ToolConfirm {
                    id: "call_4".into(),
                    name: "kivai_write_file".into(),
                    summary: "覆盖已有文件：E:\\x\\报告.md".into(),
                    preview: "新的一版\n".into(),
                    existing: Some("旧的那一版\n".into()),
                    kind: "overwrite".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许所有文件改动".into()),
                    can_remember: false,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_4", "name": "kivai_write_file",
                              "summary": "覆盖已有文件：E:\\x\\报告.md",
                              "preview": "新的一版\n",
                              "existing": "旧的那一版\n",
                              "kind": "overwrite", "canGrant": true, "grantLabel": "本轮都允许所有文件改动", "canRemember": false },
                }),
            ),
            // 精确替换那一档：`existing` 是**将被替换掉的旧片段**，`preview` 是
            // **替换成的新片段**——两者都不是整份文件。它有「本轮都允许」
            // （新建/覆盖/精确替换各记一档），没有「总是允许」。
            (
                StreamEvent::ToolConfirm {
                    id: "call_5".into(),
                    name: "kivai_edit_file".into(),
                    summary: "精确替换：E:\\x\\wechat.py\n\
                              替换 1 处（第 12 行），旧文件 3.4 KB / 80 行 → 81 行\n\
                              改之前会先备份一份。".into(),
                    preview: "    \"timeout\": 30,\n".into(),
                    existing: Some("    \"timeout\": 10,\n".into()),
                    kind: "edit".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许所有文件改动".into()),
                    can_remember: false,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_5", "name": "kivai_edit_file",
                              "summary": "精确替换：E:\\x\\wechat.py\n\
                                          替换 1 处（第 12 行），旧文件 3.4 KB / 80 行 → 81 行\n\
                                          改之前会先备份一份。",
                              "preview": "    \"timeout\": 30,\n",
                              "existing": "    \"timeout\": 10,\n",
                              "kind": "edit", "canGrant": true, "grantLabel": "本轮都允许所有文件改动", "canRemember": false },
                }),
            ),
            // 跑命令那一档：`preview` 是**逐字的命令行**（不是文件内容），
            // `existing` 是 null，而有「本轮都允许」（按程序名记）。
            (
                StreamEvent::ToolConfirm {
                    id: "call_6".into(),
                    name: "kivai_run_command".into(),
                    summary: "运行命令：cargo check --message-format=short\n\
                              程序：C:\\Users\\x\\.cargo\\bin\\cargo.exe\n\
                              工作目录：E:\\项目".into(),
                    preview: "cargo check --message-format=short".into(),
                    existing: None,
                    kind: "run".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许这个程序".into()),
                    can_remember: false,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_6", "name": "kivai_run_command",
                              "summary": "运行命令：cargo check --message-format=short\n\
                                          程序：C:\\Users\\x\\.cargo\\bin\\cargo.exe\n\
                                          工作目录：E:\\项目",
                              "preview": "cargo check --message-format=short",
                              "existing": null,
                              "kind": "run", "canGrant": true, "grantLabel": "本轮都允许这个程序", "canRemember": false },
                }),
            ),
            // 终端那一档：`preview` 是**逐字的终端命令**，`existing` 是
            // null；只有本轮按目录放行（`canGrant`），没有跨轮记住（`canRemember` false）。
            (
                StreamEvent::ToolConfirm {
                    id: "call_10".into(),
                    name: "kivai_shell".into(),
                    summary: "用终端执行命令：Remove-Item 'old.txt'\n\
                              程序：C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\n\
                              工作目录：E:\\项目（只是起点，命令可以去别处）".into(),
                    preview: "Remove-Item 'old.txt'".into(),
                    existing: None,
                    kind: "shell".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许这个目录里的终端命令".into()),
                    can_remember: false,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_10", "name": "kivai_shell",
                              "summary": "用终端执行命令：Remove-Item 'old.txt'\n\
                                          程序：C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\n\
                                          工作目录：E:\\项目（只是起点，命令可以去别处）",
                              "preview": "Remove-Item 'old.txt'",
                              "existing": null,
                              "kind": "shell", "canGrant": true, "grantLabel": "本轮都允许这个目录里的终端命令", "canRemember": false },
                }),
            ),
            // 操作界面那一档：摆的是**目标窗口/控件条件 + 动作 + 要输入的值/按键**；
            // **两种放行都不给**（`canGrant` / `canRemember` 都是 false）。
            (
                StreamEvent::ToolConfirm {
                    id: "call_11".into(),
                    name: "kivai_ui_act".into(),
                    summary: "在窗口「记事本」里给控件「编辑」设值".into(),
                    preview: "目标窗口：\"记事本\"\n\
                              PID：未指定（只按标题唯一匹配；同名窗口有多个会失败）\n\
                              控件条件：name=\"编辑\"\n\
                              匹配方式：逐字一致（大小写不敏感）。执行时会用这同一套条件重新找；\
                              找不到或找到多个就失败，不会替换成别的控件。\n\
                              动作：给控件设值\n\
                              执行方式：只走控件的 Value 模式；控件只读或没有 Value 模式就失败，\
                              不会改用键盘。\n\
                              \n新值（会逐字填进去，旧值会被整份替换；换行和空格都算内容）：\n\
                              中文测试\n"
                        .into(),
                    existing: None,
                    kind: "ui".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许操作这个窗口".into()),
                    can_remember: false,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_11", "name": "kivai_ui_act",
                              "summary": "在窗口「记事本」里给控件「编辑」设值",
                              "preview": "目标窗口：\"记事本\"\n\
                                          PID：未指定（只按标题唯一匹配；同名窗口有多个会失败）\n\
                                          控件条件：name=\"编辑\"\n\
                                          匹配方式：逐字一致（大小写不敏感）。执行时会用这同一套条件重新找；\
                                          找不到或找到多个就失败，不会替换成别的控件。\n\
                                          动作：给控件设值\n\
                                          执行方式：只走控件的 Value 模式；控件只读或没有 Value 模式就失败，\
                                          不会改用键盘。\n\
                                          \n新值（会逐字填进去，旧值会被整份替换；换行和空格都算内容）：\n\
                                          中文测试\n",
                              "existing": null,
                              "kind": "ui", "canGrant": true, "grantLabel": "本轮都允许操作这个窗口", "canRemember": false },
                }),
            ),
            // MCP 那一档：两种放行都给——「本轮都允许这个工具」和
            // 「总是允许这个工具」。两个按钮的判据分属 `Ask::grant` / `Ask::persist`，
            // 这里钉住它们各自上线后的名字。
            (
                StreamEvent::ToolConfirm {
                    id: "call_7".into(),
                    name: "mcp__demo__echo".into(),
                    summary: "想用 MCP 服务器「demo」的工具「echo」。".into(),
                    preview: "{\n  \"text\": \"你好\"\n}".into(),
                    existing: None,
                    kind: "mcp".into(),
                    can_grant: true,
                    grant_label: Some("本轮都允许这个工具".into()),
                    can_remember: true,
                },
                serde_json::json!({
                    "event": "toolConfirm",
                    "data": { "id": "call_7", "name": "mcp__demo__echo",
                              "summary": "想用 MCP 服务器「demo」的工具「echo」。",
                              "preview": "{\n  \"text\": \"你好\"\n}",
                              "existing": null,
                              "kind": "mcp", "canGrant": true, "grantLabel": "本轮都允许这个工具", "canRemember": true },
                }),
            ),
            (
                StreamEvent::ToolResult {
                    id: "call_1".into(),
                    ok: true,
                    summary: "读了 12 行".into(),
                    duration_ms: 37,
                    artifact: None,
                    output_path: None,
                    diff: None,
                    output: None,
                    output_truncated: false,
                },
                serde_json::json!({
                    "event": "toolResult",
                    "data": { "id": "call_1", "ok": true,
                              "summary": "读了 12 行", "durationMs": 37 },
                }),
            ),
            (
                StreamEvent::ToolDenied {
                    id: "call_2".into(),
                    name: "kivai_open".into(),
                    reason: "在工作目录之外".into(),
                },
                serde_json::json!({
                    "event": "toolDenied",
                    "data": { "id": "call_2", "name": "kivai_open",
                              "reason": "在工作目录之外" },
                }),
            ),
            (
                StreamEvent::ToolRound { index: 2 },
                serde_json::json!({ "event": "toolRound", "data": { "index": 2 } }),
            ),
        ];

        for (ev, want) in cases {
            let got = serde_json::to_value(&ev).unwrap();
            assert_eq!(got, want, "形状不对：{got}");
            // 反向也要能解回来：前端那边没有反向需求，但测试用 Channel 收事件时
            // 走的就是这条路（`deep::agent` 的测试），解不动的话那些测试会假红。
            let back: StreamEvent = serde_json::from_value(want).unwrap();
            let _ = back;
        }
    }

    /// 库里**已经存着**的那份 digest 没有 `note` 这个键，不能因此整条读不出来。
    ///
    /// 读不出来会走 `load_digest` 的 `.ok()` → `None`，界面上变成「还没有整理过记忆」
    /// ——一次升级把用户的整理记录抹掉，而且从现象上完全看不出是升级干的。
    /// （形状取自实库 `meta.last_memory_digest` 的真实值。）
    #[test]
    fn an_old_digest_without_note_still_deserializes() {
        let old = r#"{"added":2,"at":1792104251242,"error":null}"#;
        let d: MemoryDigest = serde_json::from_str(old).expect("旧 digest 必须还能读");
        assert_eq!(d.added, 2);
        assert!(d.note.is_none());
    }

    /// 推理等级写进 DB 的文本值；未知值（老版本/以后删掉的档位）回 Auto，
    /// 不能因为一行看不懂就让整个会话列表读不出来。
    #[test]
    fn thinking_level_round_trips_and_unknown_is_auto() {
        let all = [
            ThinkingLevel::Auto,
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ];
        for level in all {
            assert_eq!(ThinkingLevel::from_str(level.as_str()), level);
        }
        assert_eq!(ThinkingLevel::from_str("ultra"), ThinkingLevel::Auto);
        assert_eq!(ThinkingLevel::default(), ThinkingLevel::Auto);
    }

    #[test]
    fn protocol_override_resolve() {
        assert_eq!(
            ProtocolOverride::Auto.resolve(Protocol::Anthropic),
            Protocol::Anthropic
        );
        assert_eq!(
            ProtocolOverride::OpenAi.resolve(Protocol::Ollama),
            Protocol::OpenAi
        );
        assert_eq!(
            ProtocolOverride::Anthropic.resolve(Protocol::OpenAi),
            Protocol::Anthropic
        );
    }

    /// 老库里的 `settings_json` 是 `{}`；前端保存时也可能只带一部分字段。
    /// 反序列化必须永远成功，缺的键走默认。
    #[test]
    fn endpoint_settings_deserializes_empty_object() {
        let s: EndpointSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.protocol_override, ProtocolOverride::Auto);
        assert!(s.anthropic.max_tokens.is_none());

        let s: EndpointSettings = serde_json::from_str(
            r#"{"protocolOverride":"anthropic","anthropic":{"maxTokens":16384}}"#,
        )
        .unwrap();
        assert_eq!(s.protocol_override, ProtocolOverride::Anthropic);
        assert_eq!(s.anthropic.max_tokens, Some(16384));

        // 序列化给前端看时是 camelCase，且没有 model 字段。
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["protocolOverride"], "anthropic");
        assert_eq!(v["anthropic"]["maxTokens"], 16384);
        assert!(v.get("model").is_none());
    }

    /// 前端按 `third_party` 判断第三方服务商（候选排除、编辑走哪个表单）。
    /// 这里钉住序列化结果，别再退回 lowercase 的 `thirdparty`。
    #[test]
    fn endpoint_kind_serializes_third_party_with_underscore() {
        assert_eq!(
            serde_json::to_string(&EndpointKind::ThirdParty).unwrap(),
            "\"third_party\""
        );
        assert_eq!(
            serde_json::to_string(&EndpointKind::Custom).unwrap(),
            "\"custom\""
        );
        assert_eq!(EndpointKind::from_db("third_party"), EndpointKind::ThirdParty);
    }
}
