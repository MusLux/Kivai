//! `extension.json` 的解析与校验。
//!
//! ## 为什么先解到 `Raw*` 再转一遍
//!
//! serde 的 `deny_unknown_fields` 能挡住多写的字段，但挡不住「字段对了、值不对」
//! （空 id、`..` 路径、超限的 `max_bytes`、插件带 `ui`）。而扩展清单是**用户写的
//! 文件**，错在哪儿必须点名回给作者——一句 `invalid type` 帮不上忙。
//!
//! 所以这里分两步：`serde` 只管形状，下面的 `validate_*` 管语义。所有错误都带
//! `EXT_*` 码（见 `docs/extension-format.md` §9），管理器按码显示，测试按码断言。
//!
//! ## 硬顶只能调低
//!
//! 清单里的 `limits` / `max_bytes` / `max_response_bytes` 都只能比宿主的硬顶小。
//! 超了**拒绝清单**，不静默截断：静默截断会让扩展作者以为自己的上限生效了，
//! 而真正跑起来时拿到的是另一份额度。

use super::ExtError;
use crate::tools::confirm::AutoScope;
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

/// 动作数量上限。
pub const MAX_ACTIONS: usize = 32;
/// 扩展说明和动作说明的字数上限（用户 2026-12-17 定：从 300 收到 200，介绍尽量短）。
pub const MAX_DESCRIPTION_CHARS: usize = 200;
/// 一个策略插件最多请求多少个自动放行范围。
pub const MAX_POLICY_SCOPES: usize = AutoScope::ALL.len();
/// 清单文件上限（文档 §10.1）。
pub const MAX_MANIFEST_BYTES: u64 = 8 * 1024;
/// `parameters` 序列化后的上限。
pub const MAX_PARAMETERS_BYTES: usize = 8 * 1024;
/// 文本读取硬顶。
pub const HOST_TEXT_READ: usize = 256 * 1024;
/// base64 读取 / 二进制写入硬顶。
pub const HOST_BINARY: usize = 8 * 1024 * 1024;
/// 文本写入硬顶。
pub const HOST_TEXT_WRITE: usize = 64 * 1024;
/// HTTP 响应硬顶。
pub const HOST_HTTP_RESPONSE: usize = 1024 * 1024;
/// HTTP 默认超时。
pub const HOST_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// HTTP 超时硬顶。
pub const HOST_HTTP_TIMEOUT_MAX: Duration = Duration::from_secs(120);
/// 覆盖已有文件前的备份上限（和原生写工具同一条线）。
pub const HOST_BACKUP_BYTES: u64 = 8 * 1024 * 1024;
/// 扩展 `run` 的默认输出上限（每流）。原生工具仍是 `CMD_OUTPUT_BYTES`，不受影响。
pub const HOST_RUN_OUTPUT: usize = 64 * 1024;
/// 扩展 `run` 的输出上限硬顶。
pub const HOST_RUN_OUTPUT_MAX: usize = 1024 * 1024;
/// 扩展 `run` 的默认超时。
pub const HOST_RUN_TIMEOUT: Duration = Duration::from_secs(120);
/// 扩展 `run` 的超时硬顶。
pub const HOST_RUN_TIMEOUT_MAX: Duration = Duration::from_secs(1800);
/// `native` 动作 `args` 与 `run` 动作参数串的总长上限。
pub const MAX_EXEC_ARGS_BYTES: usize = 16 * 1024;
/// `run` 动作最多带多少个参数。
pub const MAX_RUN_ARGS: usize = 128;
/// MCP 插件声明的启动参数最多多少个。
pub const MAX_MCP_ARGS: usize = 64;
/// MCP 插件默认 env 最多多少项。
pub const MAX_MCP_ENV: usize = 64;
/// 命令/单个参数的长度上限（字符数）。
pub const MAX_MCP_PART_CHARS: usize = 512;
/// env 值的长度上限（字符数）。
pub const MAX_MCP_ENV_VALUE_CHARS: usize = 4096;
/// 语音模型文件上限（1 GiB）。SenseVoice int8 约 241 MB，留足以后换更大模型的空间。
pub const MAX_VOICE_MODEL_BYTES: u64 = 1024 * 1024 * 1024;
/// 语音词表文件上限。
pub const MAX_VOICE_TOKENS_BYTES: u64 = 4 * 1024 * 1024;
/// 单个 OCR 模型文件上限（256 MiB）。PP-OCR mobile 三件套合计约 20–25 MB，
/// 留足以后换更大模型的空间，也挡住误把整个数据集塞进包里的情况。
pub const MAX_OCR_MODEL_BYTES: u64 = 256 * 1024 * 1024;
/// OCR 字典文件上限。
pub const MAX_OCR_DICT_BYTES: u64 = 8 * 1024 * 1024;
/// 本地配音包（`tts` 块）的单个 ONNX 模型上限。
pub const MAX_TTS_MODEL_BYTES: u64 = 1024 * 1024 * 1024;
/// 本地配音包的词典/tokens/元数据文件上限。
pub const MAX_TTS_TEXT_BYTES: u64 = 8 * 1024 * 1024;
/// 参考音频（48 kHz 立体声 PCM16 WAV）单个文件上限。
pub const MAX_TTS_REFERENCE_AUDIO_BYTES: u64 = 64 * 1024 * 1024;
/// 一个配音包所有模型文件的总大小上限（给以后更大的引擎留余量）。
pub const MAX_TTS_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024 + 16 * 1024 * 1024;
/// 一个配音包最多声明多少个音色。
pub const MAX_TTS_VOICES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionKind {
    Tool,
    Plugin,
}

impl ExtensionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Plugin => "plugin",
        }
    }
}

/// 工具 UI 的载体。由扩展作者在清单里选，两种形态互斥、不可转换。
///
/// - `Window`（默认）：独立的 Tauri 窗口，宿主页 `extension-host.html`；
/// - `Embedded`：主窗口主区域的一整块视图，进程只在这次运行期里存在。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UiHost {
    Window,
    Embedded,
}

impl UiHost {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Embedded => "embedded",
        }
    }
}

/// 窗口里画什么。和 [`UiHost`] 是两根正交的轴：`host` 管放哪儿，`mode` 管谁画。
///
/// - `Html`（默认）：包自己的 `ui/` 页面，跑在沙箱 iframe 里；
/// - `Terminal`：**Kivai 自己画**的终端。不加载包的任何代码，因此包拿不到
///   键盘写入接口——终端只能由用户亲手操作。
/// - `Browser`：**Kivai 自己画**的浏览器（标签页 + 地址栏 + WebView2 子视图）。
///   同样不加载包的任何代码；浏览器只能由用户亲手操作，模型**驱动不了**它。
///   模型只在用户明确要求时能**读**当前活动标签页的文字（见 `deep::tools::page`）。
///
/// `Terminal` / `Browser` 只对安装目录里的内置包开放（判定在
/// `discovery::parse_package`，那里才知道 `built_in`）。这是 `manifest.rs` 文档里
/// 那条「不提供只给内置包的后门」的唯一例外，理由写在 `validate_ui` 旁边：它不
/// 授予包任何对系统的能力，提供的是**用户自己操作的界面**。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UiMode {
    #[default]
    Html,
    Terminal,
    Browser,
}

impl UiMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Terminal => "terminal",
            Self::Browser => "browser",
        }
    }

    /// 界面由 Kivai 自己画、包不提供任何页面。这两种形态都只能由用户操作。
    pub fn is_host_drawn(self) -> bool {
        matches!(self, Self::Terminal | Self::Browser)
    }
}

/// 清单可以声明的**公开能力**。
///
/// 能力不是“内置/用户”的分野：内置包和用户包读同一张表、走同一套校验和宿主
/// 实现。宿主只在这里把能力名映射到行为（连接器、管理窗口、桥方法、确认规则），
/// 不提供只给内置包用的后门。以后新的内置功能也要先把行为定义成公开能力。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capability {
    /// 读工作目录内的文件、列目录、搜索、读图片。
    FsRead,
    /// 写/改工作目录内的文件。
    FsWrite,
    /// 以 argv 方式启动进程并取回输出（含 `run` 动作）。
    ProcessRun,
    /// 原生 `kivai_shell`（终端兜底：Git Bash 或 PowerShell）。
    ProcessShell,
    /// 启动/登记已安装应用。
    AppLaunch,
    /// 用系统默认程序打开路径。
    AppOpen,
    /// 枚举窗口/控件、等待界面变化。
    UiInspect,
    /// 实际点击/输入（`kivai_ui_act`）。
    UiControl,
    /// 截图。
    ScreenCapture,
    /// 向产出登记写入。
    OutputWrite,
    /// 清单 `http` 动作的出口。
    NetHttp,
    /// **已废弃（2026-11-01）**：MCP 的开关改由「每台服务器自己的 `enabled` +
    /// 清单 `mcp` 块 + 插件开关」决定，这项能力不再参与任何判据。保留解析只为让
    /// 老包还能加载，不要在新的校验/运行时里再读它。
    McpConnect,
    /// 工具窗口获得 `window.kivai.mcp.*` 桥，用来管理 `mcp.json`。
    McpManage,
    /// 插件可以请求「这些确认框别弹了」，由用户逐项授权。
    ///
    /// 它不授予任何能力：授权的只是「问不问」，路径边界、程序黑名单、能力检查
    /// 全在确认框之前判完。带这项能力的插件**不能有动作**——判定者和执行者分开，
    /// 审计里才不会出现「这个动作是谁批的」这种糊账。
    PolicyAutoApprove,
    /// 修改 Kivai 主窗口的**外观**：背景图、字体族、几档透明度和遮罩浓度。
    ///
    /// 只碰「看起来怎样」，不碰任何功能：不能改文案、不能藏按钮、不能换布局、
    /// 不能注入脚本。宿主只接受声明式的一组字段，由主窗口按角色铺底，所以
    /// 没装这类工具时像素级不变。独立工具窗口不跟随。
    ///
    /// 2026-11-06 起**不再需要声明**，也不再逐项授权：所有工具页面都能直接调用
    /// `kivai.appearance.*`（只影响主窗口观感，没有功能边界）。这一项保留解析，
    /// 只为让已经写了它的旧包继续加载；新包不要写。
    AppearanceApply,
    /// 在本地把语音转成文字（2026-11-07）：话筒说的话写进输入框，也给模型
    /// 转写音频文件（`kivai_transcribe_audio`）用。
    ///
    /// 语音包只带模型数据（`voice` 块），推理引擎在宿主里；话筒录音和解码后的
    /// 音频文件都只在内存里处理，本机识别、不落盘、不出网。只允许插件声明，
    /// 启用前必须授权。
    VoiceInput,
    /// 在本地识别图片/扫描页里的文字（2026-12-12）。
    ///
    /// 识别包只带模型数据（`ocr` 块），推理引擎在宿主里；图片只在内存里，
    /// 不落盘、不出网。只允许插件声明，启用前必须授权。
    OcrText,
    /// 在本地把文字合成为语音（2026-12-15）。
    ///
    /// 配音包只带模型数据（`tts` 块），推理引擎在宿主里；文字和音频只在内存里，
    /// 不出网。只允许插件声明，启用前必须授权。
    VoiceOutput,
    /// 在 loopback 上开一个 MCP 中转，让本机其他 Agent 应用来领任务、交结果。
    ///
    /// 它**不是**给插件自己的动作开网络权限：监听、令牌、任务库都在宿主里，
    /// 插件只负责开/关这张门。和中转里的 Worker 是对等关系，宿主不代管对方的
    /// 权限、文件或执行。
    RelayHost,
}

impl Capability {
    pub const ALL: [Self; 19] = [
        Self::FsRead,
        Self::FsWrite,
        Self::ProcessRun,
        Self::ProcessShell,
        Self::AppLaunch,
        Self::AppOpen,
        Self::UiInspect,
        Self::UiControl,
        Self::ScreenCapture,
        Self::OutputWrite,
        Self::NetHttp,
        Self::McpConnect,
        Self::McpManage,
        Self::PolicyAutoApprove,
        Self::AppearanceApply,
        Self::VoiceInput,
        Self::OcrText,
        Self::VoiceOutput,
        Self::RelayHost,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FsRead => "fs.read",
            Self::FsWrite => "fs.write",
            Self::ProcessRun => "process.run",
            Self::ProcessShell => "process.shell",
            Self::AppLaunch => "app.launch",
            Self::AppOpen => "app.open",
            Self::UiInspect => "ui.inspect",
            Self::UiControl => "ui.control",
            Self::ScreenCapture => "screen.capture",
            Self::OutputWrite => "output.write",
            Self::NetHttp => "net.http",
            Self::McpConnect => "mcp.connect",
            Self::McpManage => "mcp.manage",
            Self::PolicyAutoApprove => "policy.auto_approve",
            Self::AppearanceApply => "appearance.apply",
            Self::VoiceInput => "voice.input",
            Self::OcrText => "ocr.text",
            Self::VoiceOutput => "voice.output",
            Self::RelayHost => "relay.host",
        }
    }

    /// 给授权对话框用的短标题。
    pub fn title(self) -> &'static str {
        match self {
            Self::FsRead => "读取文件",
            Self::FsWrite => "写入文件",
            Self::ProcessRun => "运行程序",
            Self::ProcessShell => "终端命令",
            Self::AppLaunch => "启动应用",
            Self::AppOpen => "打开文件",
            Self::UiInspect => "查看界面",
            Self::UiControl => "操作界面",
            Self::ScreenCapture => "截屏",
            Self::OutputWrite => "登记产出",
            Self::NetHttp => "网络请求",
            Self::McpConnect => "连接 MCP",
            Self::McpManage => "管理 MCP 配置",
            Self::PolicyAutoApprove => "自动放行确认",
            Self::AppearanceApply => "修改界面外观",
            Self::VoiceInput => "语音输入",
            Self::OcrText => "文字识别",
            Self::VoiceOutput => "配音",
            Self::RelayHost => "本机 Agent 中转",
        }
    }

    /// 一句话说明这项能力能做什么、不能做什么。
    pub fn description(self) -> &'static str {
        match self {
            Self::FsRead => "读取工作目录里的文件、列目录、搜索、读图片。",
            Self::FsWrite => "在工作目录里新建或修改文件；每次写入仍按原生规则确认。",
            Self::ProcessRun => "启动程序并取回输出；白名单、工作目录、确认规则与原生工具一致。",
            Self::ProcessShell => "通过终端（Git Bash 或 PowerShell）执行命令。",
            Self::AppLaunch => "启动开始菜单里登记的应用。",
            Self::AppOpen => "用系统默认程序打开工作目录里的路径。",
            Self::UiInspect => "枚举窗口和控件、等待界面变化（只读）。",
            Self::UiControl => "点击、输入等实际操作窗口；每次操作仍会确认。",
            Self::ScreenCapture => "截取窗口画面或读取图片。",
            Self::OutputWrite => "把文件路径登记成对话里的产出。",
            Self::NetHttp => "让 http 动作访问网络；地址仍受 https/本机限制。",
            Self::McpConnect => "已废弃：本地 MCP 改由清单 mcp 块声明，这项能力不再生效。",
            Self::McpManage => "在工具界面里管理远端服务器（含每台自己的开关）和本地插件的环境变量。",
            Self::PolicyAutoApprove => "决定哪些确认框不用弹；不改变任何能力边界。",
            Self::AppearanceApply => {
                "给 Kivai 主窗口换背景图和字体；只影响外观，不改文案、按钮和任何功能。"
            }
            Self::VoiceInput => {
                "在本机把语音转成文字：话筒说的话写进输入框，也给模型转写音频文件用；\
                 音频只在内存里，不落盘、不出网。"
            }
            Self::OcrText => {
                "把图片和扫描页里的文字在本地识别出来；图片只在内存里，不落盘、不出网。"
            }
            Self::VoiceOutput => {
                "在本机把文字合成为语音；文字和音频只在内存里，不出网。"
            }
            Self::RelayHost => {
                "在本机 loopback 上开一个 MCP 中转，让其他 Agent 应用领取任务并交回结果；\
                 对方和 Kivai 是对等关系，Kivai 不管控它的权限、文件或执行。"
            }
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|capability| capability.as_str() == value)
    }

    /// 是否需要用户逐项授权。下面 4 项各有自己的入口（或本来就无门槛），不重复问。
    ///
    /// `appearance.apply` 只改主窗口的观感，碰不到文案、按钮、布局和 DOM，
    /// 2026-11-06 起和 MCP 管理一样直接放行；旧包声明了也照常加载，只是不再
    /// 出现在授权框里。
    pub fn needs_grant(self) -> bool {
        !matches!(
            self,
            Self::McpConnect
                | Self::McpManage
                | Self::PolicyAutoApprove
                | Self::AppearanceApply
        )
    }

    /// 只对某一类包有意义的能力。`None` 表示两类包都能用。
    pub fn required_kind(self) -> Option<ExtensionKind> {
        match self {
            Self::McpConnect
            | Self::PolicyAutoApprove
            | Self::VoiceInput
            | Self::OcrText
            | Self::VoiceOutput
            | Self::RelayHost => Some(ExtensionKind::Plugin),
            Self::McpManage | Self::AppearanceApply => Some(ExtensionKind::Tool),
            _ => None,
        }
    }

    pub fn allows_kind(self, kind: ExtensionKind) -> bool {
        self.required_kind().map_or(true, |required| required == kind)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expose {
    Both,
    Model,
    Ui,
}

impl Expose {
    pub fn allows_model(self) -> bool {
        matches!(self, Self::Both | Self::Model)
    }

    pub fn allows_ui(self) -> bool {
        matches!(self, Self::Both | Self::Ui)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadEncoding {
    Utf8,
    Base64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteEncoding {
    Utf8,
    Base64,
    DataUrl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// 校验通过后的一个动作。
#[derive(Clone, Debug)]
pub struct ActionSpec {
    pub id: String,
    pub title: String,
    pub description: String,
    pub parameters: Value,
    pub expose: Expose,
    pub requires_window: bool,
    /// 只可能是 `false`（只读）或 `true`（写/HTTP，或清单显式加严）。
    pub needs_confirmation: bool,
    pub limits: Limits,
    pub exec: Exec,
}

impl ActionSpec {
    /// 给模型的工具名。只在这里生成，扩展不能自报。
    pub fn tool_name(&self, extension_id: &str) -> String {
        format!("ext__{extension_id}__{}", self.id)
    }
}

/// 动作的有效上限（已经和宿主的硬顶取过 min）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub max_input_bytes: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub max_items: Option<usize>,
    pub timeout: Option<Duration>,
    pub max_timeout: Option<Duration>,
}

/// `run` 动作的两种模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// 隐藏窗口、捕获输出、可超时/取消（默认）。
    Capture,
    /// 新控制台窗口、不捕获、不等待、不杀；子进程活过 Kivai。
    Detach,
}

#[derive(Clone, Debug)]
pub enum Exec {
    FileRead {
        path: String,
        encoding: ReadEncoding,
        max_bytes: usize,
    },
    FileWrite {
        path: String,
        content: String,
        encoding: WriteEncoding,
        create_dirs: bool,
        max_bytes: usize,
    },
    Http {
        method: HttpMethod,
        url: String,
        headers: Vec<(String, String)>,
        body: Option<String>,
        max_response_bytes: usize,
    },
    /// 转发给原生工具。`args` 里的字符串可以写 `${param}`。
    Native {
        tool: String,
        args: Value,
    },
    /// 启动一个 exe/com 或命令宿主。`args` 元素可以写 `${param}`。
    Run {
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        mode: RunMode,
        max_output_bytes: usize,
        timeout: Duration,
    },
}

impl Exec {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::FileRead { .. } => "file_read",
            Self::FileWrite { .. } => "file_write",
            Self::Http { .. } => "http",
            Self::Native { .. } => "native",
            Self::Run { .. } => "run",
        }
    }
}

/// 校验通过后的整份清单。
#[derive(Clone, Debug)]
pub struct ExtensionManifest {
    /// 解析时已经在 `RawManifest` 上校验过（只认 1）；这里保留是因为它是包的身份
    /// 之一，管理器/以后写回清单都用得上，不是死字段。
    #[allow(dead_code)]
    pub schema: u32,
    pub kind: ExtensionKind,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub icon: Option<String>,
    pub default_enabled: bool,
    pub capabilities: Vec<Capability>,
    /// 请求自动放行的范围（`policy.auto_approve`）。只在带那项能力的插件里非空；
    /// 生效与否还看用户授权，清单说了不算。
    pub policy_scopes: Vec<AutoScope>,
    pub ui: Option<UiSpec>,
    pub actions: Vec<ActionSpec>,
    /// 插件声明的本地 MCP 服务器（2026-11-01）。一台服务器一张插件卡；
    /// 命令在包根目录下执行，`env` 是默认值，用户可以覆盖。
    pub mcp: Option<McpSpec>,
    /// 插件声明的语音模型（2026-11-07）。只有带 `voice.input` 能力的插件能写，
    /// 包内文件只提供模型数据，推理由宿主的语音引擎完成。
    pub voice: Option<VoiceSpec>,
    /// 插件声明的 OCR 模型（2026-12-12）。只有带 `ocr.text` 能力的插件能写，
    /// 包内文件只提供检测/方向/识别模型和字典，推理由宿主的 OCR 引擎完成。
    pub ocr: Option<OcrSpec>,
    /// 插件声明的本地配音模型（2026-12-15）。只有带 `voice.output` 能力的插件
    /// 能写，包内文件只提供模型/词典数据，推理由宿主的配音引擎完成。
    pub tts: Option<TtsSpec>,
}

impl ExtensionManifest {
    pub fn has_capability(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

#[derive(Clone, Debug)]
pub struct UiSpec {
    pub mode: UiMode,
    pub host: UiHost,
    pub entry: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub min_width: u32,
    pub min_height: u32,
}

impl UiSpec {
    /// 默认尺寸（文档 §3.2）。
    pub const DEFAULT_WIDTH: u32 = 900;
    pub const DEFAULT_HEIGHT: u32 = 640;
    pub const DEFAULT_MIN_WIDTH: u32 = 480;
    pub const DEFAULT_MIN_HEIGHT: u32 = 360;
}

/// 插件声明的本地 MCP 服务器。
///
/// `command` / `args` 相对包根目录执行（`cwd` = 包根）。`env` 是默认值，
/// 用户可以在配置工具里按 key 覆盖；覆盖值不进命令哈希——命令哈希锁的是
/// **包作者写的那条命令**，不是用户自己的配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
}

impl McpSpec {
    /// 首次启用确认绑定的命令哈希。
    ///
    /// 每个字段先写长度再写内容，避免 `["ab","c"]` 和 `["a","bc"]` 拼出同一串。
    /// 清单校验已经拒绝控制字符，所以这里不需要再处理 NUL。
    pub fn command_hash(&self) -> String {
        use sha2::{Digest, Sha256};

        fn part(hasher: &mut Sha256, value: &str) {
            hasher.update((value.len() as u64).to_le_bytes());
            hasher.update(value.as_bytes());
        }

        let mut hasher = Sha256::new();
        part(&mut hasher, "kivai-mcp-1");
        part(&mut hasher, &self.command);
        part(&mut hasher, &self.args.len().to_string());
        for arg in &self.args {
            part(&mut hasher, arg);
        }
        part(&mut hasher, &self.env.len().to_string());
        for (key, value) in &self.env {
            part(&mut hasher, key);
            part(&mut hasher, value);
        }
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

// ─────────────────────────── 原始形状 ───────────────────────────

/// 校验通过后的 `voice` 块（2026-11-07）。
///
/// 这是一份**模型包**声明：`model` / `tokens` 是包内相对路径，`engine` 决定
/// 宿主用哪个推理后端。语音包不能带动作或界面——它的全部作用是给宿主提供
/// 模型数据，能力边界只有 `voice.input` 一项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceSpec {
    /// 推理后端。v1 只有 `sensevoice`。
    pub engine: String,
    /// ONNX 模型文件的包内相对路径。
    pub model: String,
    /// 词表文件的包内相对路径。
    pub tokens: String,
    /// `auto` 或 SenseVoice 支持的语种之一。
    pub language: String,
    /// 是否启用逆文本规整（数字、时间等转成书面写法）。
    pub itn: bool,
    /// 模型文件的 SHA-256（小写十六进制）。可选；写了就在加载前校验。
    pub sha256: Option<String>,
}

/// 校验通过后的 `ocr` 块（2026-12-12）。
///
/// 和语音包同一套规矩：这是一份**模型包**声明，四个文件都是包内相对路径，
/// 不能带动作或界面。`engine` 决定宿主用哪个推理后端（v1 只有 `ppocr`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OcrSpec {
    /// 推理后端。v1 只有 `ppocr`（PP-OCR mobile：检测 + 方向 + 识别）。
    pub engine: String,
    /// 文本检测模型（DBNet）。
    pub det: String,
    /// 方向分类模型（0°/180°）。
    pub cls: String,
    /// 文本识别模型（CTC）。
    pub rec: String,
    /// 识别字典（每行一个字符）。
    pub dict: String,
    /// 支持的语种。默认 `["zh", "en"]`。
    pub languages: Vec<String>,
    /// 各模型文件的 SHA-256（小写十六进制）。可选；写了就在加载前校验。
    pub det_sha256: Option<String>,
    pub cls_sha256: Option<String>,
    pub rec_sha256: Option<String>,
}

/// 配音包声明的一个音色（`tts.voices` 的一项）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TtsVoice {
    /// 传给引擎 / 配置里保存的音色 id。
    pub id: String,
    /// 界面显示的名字；没写时等于 id。
    pub label: String,
    /// 该提供方的默认音色；至多一个。
    pub default: bool,
    /// 自定义音色的参考音频（包内相对路径，48 kHz 立体声 PCM16 WAV）。
    /// 只有 `moss-nano` 引擎允许；内置音色为 `None`。
    pub reference_audio: Option<String>,
}

/// Matcha 引擎的清单字段（`tts.engine = "matcha"`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchaTts {
    pub voices: Vec<TtsVoice>,
    /// 声学模型 ONNX。
    pub model: String,
    /// 声码器 ONNX（vocos）。
    pub vocoder: String,
    /// 发音词典（每行：词 + 音素）。
    pub lexicon: String,
    /// 音素 token 表。
    pub tokens: String,
    pub sample_rate: u32,
    pub hop_length: usize,
    pub mel_bins: usize,
    /// 各模型文件的 SHA-256（小写十六进制）。键只能是 model/vocoder/lexicon/tokens。
    pub sha256: std::collections::BTreeMap<String, String>,
}

/// MOSS-TTS-Nano 引擎的清单字段（`tts.engine = "moss-nano"`）。
///
/// `.onnx` 引用的外部 `.data` 也写成显式字段，一起参与路径/大小/哈希校验；
/// ORT 加载时按 `.onnx` 内记录的相对路径从同目录查找权重。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MossTts {
    pub voices: Vec<TtsVoice>,
    /// 清单声明接受宿主在界面上追加/管理克隆音色（`tts.voiceClone`）。
    /// 克隆音色放在包内 `voices/` 目录里，不进这份清单。
    pub voice_clone: bool,
    /// 选中的模型变体名（`tts.variant`，不写默认 `int8`；旧平铺形状是
    /// 隐式的 `default`）。下面 5 个语言模型字段已经是按这个变体解析后的路径。
    pub variant: String,
    pub tts_meta: String,
    pub codec_meta: String,
    pub prompt_manifest: String,
    pub tokenizer: String,
    pub prefill: String,
    pub decode_step: String,
    pub local_fixed_sampled_frame: String,
    pub global_data: String,
    pub local_data: String,
    pub codec_encode: String,
    pub codec_encode_data: String,
    pub codec_decode: String,
    pub codec_decode_data: String,
    pub sample_rate: u32,
    /// 各文件字段名 / `voice:<id>` 的 SHA-256（小写十六进制）。
    pub sha256: std::collections::BTreeMap<String, String>,
}

/// 校验通过后的 `tts` 块（2026-12-15）。
///
/// 和 `voice` / `ocr` 一样是**模型包**声明：所有文件都是包内相对路径，不能带
/// 动作、界面、MCP 或自动放行。引擎决定宿主用哪个推理后端：
/// - `Matcha`：`engine = "matcha"`，16 kHz 单声道，支持语速；
/// - `MossNano`：`engine = "moss-nano"`，48 kHz 立体声，支持参考音频，不支持语速。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TtsSpec {
    Matcha(Box<MatchaTts>),
    MossNano(Box<MossTts>),
}

impl TtsSpec {
    /// 引擎标识（清单里的 `tts.engine`）。
    pub fn engine(&self) -> &'static str {
        match self {
            Self::Matcha(_) => "matcha",
            Self::MossNano(_) => "moss-nano",
        }
    }

    pub fn voices(&self) -> &[TtsVoice] {
        match self {
            Self::Matcha(t) => &t.voices,
            Self::MossNano(t) => &t.voices,
        }
    }

    #[cfg(test)]
    pub fn sample_rate(&self) -> u32 {
        match self {
            Self::Matcha(t) => t.sample_rate,
            Self::MossNano(t) => t.sample_rate,
        }
    }

    pub fn supports_speed(&self) -> bool {
        matches!(self, Self::Matcha(_))
    }

    /// 引擎是否支持用参考音频做音色（目前只有 moss-nano）。
    pub fn supports_reference_audio(&self) -> bool {
        matches!(self, Self::MossNano(_))
    }

    /// 选中的模型变体名（只有 moss-nano 有）；提示缺文件时带上。
    pub fn moss_variant(&self) -> Option<&str> {
        match self {
            Self::Matcha(_) => None,
            Self::MossNano(t) => Some(&t.variant),
        }
    }

    /// 插件是否声明接受宿主在界面上追加克隆音色（`tts.voiceClone`）。
    /// 校验时已经保证只有支持参考音频的引擎能写 true。
    pub fn voice_clone(&self) -> bool {
        match self {
            Self::Matcha(_) => false,
            Self::MossNano(t) => t.voice_clone,
        }
    }

    /// 一次本地合成的等待上限（含首次载入模型）。
    pub fn timeout_secs(&self) -> u64 {
        match self {
            Self::Matcha(_) => 300,
            Self::MossNano(_) => 600,
        }
    }

    /// 空闲多久后卸载引擎释放内存；`None` = 不自动卸载。
    #[cfg(test)]
    pub fn idle_ttl_secs(&self) -> Option<u64> {
        match self {
            Self::Matcha(_) => None,
            Self::MossNano(_) => Some(300),
        }
    }

    /// 提供方状态检查用的文件清单（界面标签，包内相对路径）。MOSS 参考音频
    /// 也逐项列出。
    pub fn required_files(&self) -> Vec<(&'static str, &str)> {
        match self {
            Self::Matcha(t) => vec![
                ("声学模型", t.model.as_str()),
                ("声码器", t.vocoder.as_str()),
                ("发音词典", t.lexicon.as_str()),
                ("音素表", t.tokens.as_str()),
            ],
            Self::MossNano(t) => {
                let mut out = vec![
                    ("TTS 图描述", t.tts_meta.as_str()),
                    ("Codec 图描述", t.codec_meta.as_str()),
                    ("提示清单", t.prompt_manifest.as_str()),
                    ("分词器", t.tokenizer.as_str()),
                    ("Prefill 模型", t.prefill.as_str()),
                    ("Decode 模型", t.decode_step.as_str()),
                    ("固定采样模型", t.local_fixed_sampled_frame.as_str()),
                    ("全局权重", t.global_data.as_str()),
                    ("Local 权重", t.local_data.as_str()),
                    ("Codec 编码模型", t.codec_encode.as_str()),
                    ("Codec 编码权重", t.codec_encode_data.as_str()),
                    ("Codec 解码模型", t.codec_decode.as_str()),
                    ("Codec 解码权重", t.codec_decode_data.as_str()),
                ];
                for voice in &t.voices {
                    if let Some(path) = &voice.reference_audio {
                        out.push(("参考音频", path.as_str()));
                    }
                }
                out
            }
        }
    }

    #[cfg(test)]
    pub fn sha256(&self) -> &std::collections::BTreeMap<String, String> {
        match self {
            Self::Matcha(t) => &t.sha256,
            Self::MossNano(t) => &t.sha256,
        }
    }

    #[cfg(test)]
    pub fn matcha(&self) -> Option<&MatchaTts> {
        match self {
            Self::Matcha(t) => Some(t),
            Self::MossNano(_) => None,
        }
    }

    #[cfg(test)]
    pub fn moss_nano(&self) -> Option<&MossTts> {
        match self {
            Self::MossNano(t) => Some(t),
            Self::Matcha(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema: u32,
    kind: ExtensionKind,
    id: String,
    name: String,
    version: String,
    description: String,
    icon: Option<String>,
    default_enabled: Option<bool>,
    #[serde(default)]
    capabilities: Vec<String>,
    /// 自动放行策略。只有带 `policy.auto_approve` 能力的插件能写。
    policy: Option<RawPolicy>,
    ui: Option<RawUi>,
    #[serde(default)]
    actions: Vec<RawAction>,
    /// 本地 MCP 服务器声明。和 `actions` 互斥；只允许插件。
    mcp: Option<RawMcp>,
    /// 语音模型声明。只允许插件，且必须同时声明 `voice.input` 能力。
    voice: Option<RawVoice>,
    /// OCR 模型声明。只允许插件，且必须同时声明 `ocr.text` 能力。
    ocr: Option<RawOcr>,
    /// 本地配音模型声明。只允许插件，且必须同时声明 `voice.output` 能力。
    tts: Option<RawTts>,
    /// 旧版清单遗留的上级模块字段。扩展清单已经没有这个字段，但用户盘上
    /// 已装好的旧包（例如本地 MCP 插件）可能还写着 `"modules": []`；这里
    /// 只为兼容旧包而接受，读入后直接忽略，不建模块、不参与归属。
    #[serde(default, rename = "modules")]
    _legacy_modules: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOcr {
    engine: String,
    det: String,
    cls: String,
    rec: String,
    dict: String,
    #[serde(default)]
    languages: Option<Vec<String>>,
    det_sha256: Option<String>,
    cls_sha256: Option<String>,
    rec_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVoice {
    engine: String,
    model: String,
    tokens: String,
    #[serde(default)]
    language: Option<String>,
    itn: Option<bool>,
    sha256: Option<String>,
}

/// 原始的 `tts` 块。按 `engine` 分派到各自的严格结构：已知引擎的未知字段、
/// 缺失字段是清单 JSON 错误；未知引擎保留原文，由 `validate_tts` 统一报
/// `EXT_TTS_ENGINE_UNKNOWN`（文案列出全部可用引擎）。
enum RawTts {
    Matcha(RawMatchaTts),
    MossNano(RawMossTts),
    Unknown { engine: String },
}

impl<'de> Deserialize<'de> for RawTts {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Some(object) = value.as_object() else {
            return Err(<D::Error as serde::de::Error>::custom("tts 必须是 JSON 对象"));
        };
        let Some(engine_value) = object.get("engine") else {
            return Err(<D::Error as serde::de::Error>::missing_field("engine"));
        };
        let Some(engine) = engine_value.as_str() else {
            return Err(<D::Error as serde::de::Error>::custom("tts.engine 必须是字符串"));
        };
        match engine.trim().to_ascii_lowercase().as_str() {
            "matcha" => serde_json::from_value::<RawMatchaTts>(value)
                .map(RawTts::Matcha)
                .map_err(<D::Error as serde::de::Error>::custom),
            "moss-nano" => serde_json::from_value::<RawMossTts>(value)
                .map(RawTts::MossNano)
                .map_err(<D::Error as serde::de::Error>::custom),
            _ => Ok(RawTts::Unknown {
                engine: engine.to_string(),
            }),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMatchaTts {
    #[serde(rename = "engine")]
    _engine: String,
    #[serde(default)]
    voices: Vec<RawTtsVoice>,
    #[serde(default, rename = "voiceClone")]
    voice_clone: bool,
    model: String,
    vocoder: String,
    lexicon: String,
    tokens: String,
    #[serde(default, rename = "sampleRate")]
    sample_rate: Option<u32>,
    #[serde(default, rename = "hopLength")]
    hop_length: Option<usize>,
    #[serde(default, rename = "melBins")]
    mel_bins: Option<usize>,
    #[serde(default)]
    sha256: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMossTts {
    #[serde(rename = "engine")]
    _engine: String,
    #[serde(default)]
    voices: Vec<RawTtsVoice>,
    #[serde(default, rename = "voiceClone")]
    voice_clone: bool,
    #[serde(rename = "ttsMeta")]
    tts_meta: String,
    #[serde(rename = "codecMeta")]
    codec_meta: String,
    #[serde(rename = "promptManifest")]
    prompt_manifest: String,
    tokenizer: String,
    #[serde(rename = "codecEncode")]
    codec_encode: String,
    #[serde(rename = "codecEncodeData")]
    codec_encode_data: String,
    #[serde(rename = "codecDecode")]
    codec_decode: String,
    #[serde(rename = "codecDecodeData")]
    codec_decode_data: String,
    /// 选中的模型变体名；不写默认 `int8`。只有写了 `variants` 时才能用。
    #[serde(default)]
    variant: Option<String>,
    /// 语言模型的多版本权重（例如 `int8` / `official`）。公共文件（元数据、
    /// 分词器、Codec）留在 `tts` 顶层，只有语言模型的 5 个文件放进变体。
    #[serde(default)]
    variants: Option<std::collections::BTreeMap<String, RawMossVariant>>,
    // 旧形状（没有 `variants`）：5 个语言模型字段平铺在 `tts` 下，当作一个
    // 隐式变体。新形状里这些字段不允许再平铺。
    #[serde(default)]
    prefill: Option<String>,
    #[serde(default, rename = "decodeStep")]
    decode_step: Option<String>,
    #[serde(default, rename = "localFixedSampledFrame")]
    local_fixed_sampled_frame: Option<String>,
    #[serde(default, rename = "globalData")]
    global_data: Option<String>,
    #[serde(default, rename = "localData")]
    local_data: Option<String>,
    #[serde(rename = "sampleRate")]
    sample_rate: u32,
    #[serde(default)]
    sha256: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMossVariant {
    prefill: String,
    #[serde(rename = "decodeStep")]
    decode_step: String,
    #[serde(rename = "localFixedSampledFrame")]
    local_fixed_sampled_frame: String,
    #[serde(rename = "globalData")]
    global_data: String,
    #[serde(rename = "localData")]
    local_data: String,
    #[serde(default)]
    sha256: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTtsVoice {
    id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    default: bool,
    #[serde(default, rename = "referenceAudio")]
    reference_audio: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMcp {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, serde_json::Value>,
}

/// `policy` 块。目前只有一项，用嵌套 object 是为了以后加别的策略旋钮时
/// 不用把顶层字段再撑一圈。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    #[serde(default)]
    auto_approve: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUi {
    mode: String,
    host: Option<String>,
    /// `html` 模式必须有；`terminal` 模式不需要（也没有包内页面可服务）。
    /// 缺字段按空串处理，由 [`validate_ui`] 按模式分别判。
    #[serde(default)]
    entry: String,
    title: String,
    width: Option<u32>,
    height: Option<u32>,
    min_width: Option<u32>,
    min_height: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAction {
    id: String,
    title: String,
    description: String,
    parameters: Value,
    expose: Option<String>,
    requires_window: Option<bool>,
    confirmation: Option<String>,
    limits: Option<RawLimits>,
    exec: Value,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    max_input_bytes: Option<usize>,
    max_output_bytes: Option<usize>,
    max_items: Option<usize>,
    timeout_ms: Option<u64>,
    max_timeout_ms: Option<u64>,
}

// ─────────────────────────── 入口 ───────────────────────────

/// 只读清单声明的 `kind`。
///
/// 「关联任意目录」的时候没有 `ExtensionTool` / `ExtensionPlugin` 这层目录来
/// 说明种类，只能先看清单自己写了什么，再用 [`parse`] 按那一档做完整校验。
/// 这里只做大小、UTF-8 和 JSON 形状的检查，别的字段一律交给 `parse`。
pub fn declared_kind(bytes: &[u8]) -> Result<ExtensionKind, ExtError> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ExtError::new(
            "EXT_MANIFEST_READ",
            format!(
                "extension.json 有 {} 字节，超过 {} 字节上限。",
                bytes.len(),
                MAX_MANIFEST_BYTES
            ),
        ));
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err(ExtError::new(
            "EXT_MANIFEST_READ",
            "extension.json 不是 UTF-8 编码。",
        ));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| ExtError::new("EXT_MANIFEST_JSON", format!("extension.json 不是合法 JSON：{e}")))?;
    match value.get("kind").and_then(Value::as_str) {
        Some("tool") => Ok(ExtensionKind::Tool),
        Some("plugin") => Ok(ExtensionKind::Plugin),
        Some(other) => Err(ExtError::new(
            "EXT_KIND",
            format!("清单的 kind 只能是 tool 或 plugin，现在是「{other}」。"),
        )),
        None => Err(ExtError::new(
            "EXT_KIND",
            "清单缺少 kind（tool 或 plugin）。",
        )),
    }
}

/// 解析一份清单。`expected_kind` 来自包所在目录（`ExtensionTool` / `ExtensionPlugin`）。
pub fn parse(bytes: &[u8], expected_kind: ExtensionKind, package_root: &Path) -> Result<ExtensionManifest, ExtError> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ExtError::new(
            "EXT_MANIFEST_READ",
            format!(
                "extension.json 有 {} 字节，超过 {} 字节上限。",
                bytes.len(),
                MAX_MANIFEST_BYTES
            ),
        ));
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err(ExtError::new(
            "EXT_MANIFEST_READ",
            "extension.json 不是 UTF-8 编码。",
        ));
    }
    let raw: RawManifest = serde_json::from_slice(bytes)
        .map_err(|e| ExtError::new("EXT_MANIFEST_JSON", format!("extension.json 不是合法的清单：{e}")))?;

    if raw.schema != 1 {
        return Err(ExtError::new(
            "EXT_SCHEMA_VERSION",
            format!("不认识的清单版本 {}。v1 只认 schema = 1。", raw.schema),
        ));
    }
    if raw.kind != expected_kind {
        return Err(ExtError::new(
            "EXT_KIND",
            format!(
                "清单写的是 kind = \"{}\"，但它放在 {} 目录里。",
                raw.kind.as_str(),
                match expected_kind {
                    ExtensionKind::Tool => "ExtensionTool",
                    ExtensionKind::Plugin => "ExtensionPlugin",
                }
            ),
        ));
    }
    validate_id(&raw.id)?;
    validate_text("名称", &raw.name, 1, 60)?;
    validate_semver(&raw.version)?;
    validate_text("说明", &raw.description, 1, MAX_DESCRIPTION_CHARS)?;
    // `icon` 字段必须存在，但允许空字符串：空值表示管理器显示默认图标。
    // 缺字段是清单错误，不做兼容推断——用户 2026-10-25 明确要求严格。
    let icon = match raw.icon {
        None => {
            return Err(ExtError::new(
                "EXT_ICON_REQUIRED",
                "清单必须包含 icon 字段；没有图标文件就写空字符串 \"\"。",
            ));
        }
        Some(icon) if icon.trim().is_empty() => None,
        Some(icon) => {
            let icon = icon.trim().to_string();
            validate_icon(&icon)?;
            Some(icon)
        }
    };

    let capabilities = validate_capabilities(&raw.capabilities, raw.kind)?;
    // 中转是宿主服务，只有内置的那个包能开关它。让第三方包声明这项能力，
    // 用户会看到一个「授权后能控制中转」的对话框，实际上什么也控制不了。
    if capabilities.contains(&Capability::RelayHost)
        && raw.id != crate::relay::PLUGIN_ID
    {
        return Err(ExtError::new(
            "EXT_CAPABILITY_INVALID",
            "能力「relay.host」只能由内置的「本机 Agent 中转」插件声明。",
        ));
    }
    let policy_scopes = validate_policy(raw.policy, &capabilities, raw.actions.len())?;
    let has_mcp = raw.mcp.is_some();
    let mcp = validate_mcp(raw.mcp, raw.kind, &capabilities, &raw.actions)?;
    let voice = validate_voice(
        raw.voice,
        raw.kind,
        &capabilities,
        raw.actions.is_empty(),
        has_mcp,
        !policy_scopes.is_empty(),
        package_root,
    )?;
    let ocr = validate_ocr(
        raw.ocr,
        raw.kind,
        &capabilities,
        raw.actions.is_empty(),
        has_mcp,
        !policy_scopes.is_empty(),
        voice.is_some(),
        package_root,
    )?;
    let tts = validate_tts(
        raw.tts,
        raw.kind,
        &capabilities,
        raw.actions.is_empty(),
        has_mcp,
        !policy_scopes.is_empty(),
        voice.is_some(),
        ocr.is_some(),
        package_root,
    )?;

    let ui = match (&raw.kind, raw.ui) {
        (ExtensionKind::Tool, Some(ui)) => Some(validate_ui(ui, package_root)?),
        (ExtensionKind::Tool, None) => {
            return Err(ExtError::new("EXT_UI_REQUIRED", "工具必须带 ui（工具界面）配置。"));
        }
        (ExtensionKind::Plugin, Some(_)) => {
            return Err(ExtError::new("EXT_UI_FORBIDDEN", "插件不能带 ui——插件没有窗口。"));
        }
        (ExtensionKind::Plugin, None) => None,
    };

    // 终端和浏览器都只由用户操作。有动作就等于给模型开了一条「间接操作它」的
    // 入口，而那正好是这两种模式唯一要保证的事——所以这里直接拒，而不是运行时忽略。
    if let Some(ui) = ui.as_ref().filter(|u| u.mode.is_host_drawn())
        && !raw.actions.is_empty()
    {
        return Err(ExtError::new(
            "EXT_UI_ACTIONS_FORBIDDEN",
            format!(
                "ui.mode = \"{}\" 的工具不能有 actions：这种界面只能由用户亲手操作，\
                 模型不能通过动作间接驱动它。",
                ui.mode.as_str()
            ),
        ));
    }

    if raw.actions.len() > MAX_ACTIONS {
        return Err(ExtError::new(
            "EXT_ACTION_KIND_INVALID",
            format!("动作最多 {MAX_ACTIONS} 个，清单里有 {} 个。", raw.actions.len()),
        ));
    }
    // 普通插件靠声明式动作做事，零动作就是什么也做不了。有两类例外：声明了
    // 公开能力的插件由宿主提供运行期行为；带 `mcp` 块的插件把工具交给本地 MCP
    // 服务器。这条对内置和用户包完全一样。
    if raw.kind == ExtensionKind::Plugin
        && raw.actions.is_empty()
        && capabilities.is_empty()
        && mcp.is_none()
    {
        return Err(ExtError::new(
            "EXT_ACTION_KIND_INVALID",
            "插件至少要有一个动作、一个 mcp 块，或者声明一项宿主能力。",
        ));
    }

    let mut actions = Vec::with_capacity(raw.actions.len());
    let mut seen = std::collections::HashSet::new();
    for raw_action in raw.actions {
        let action = validate_action(raw_action, raw.kind)?;
        if !seen.insert(action.id.clone()) {
            return Err(ExtError::new(
                "EXT_ACTION_ID_DUPLICATE",
                format!("动作 id「{}」在同一个包里出现了两次。", action.id),
            ));
        }
        actions.push(action);
    }

    Ok(ExtensionManifest {
        schema: raw.schema,
        kind: raw.kind,
        id: raw.id,
        name: raw.name.trim().to_string(),
        version: raw.version,
        description: raw.description.trim().to_string(),
        icon,
        default_enabled: raw.default_enabled.unwrap_or(false),
        capabilities,
        policy_scopes,
        ui,
        actions,
        mcp,
        voice,
        ocr,
        tts,
    })
}

/// 校验 `mcp` 块。
///
/// 三件事在这里一次说清：只允许插件；不能和声明式动作/自动放行策略同时出现；
/// 命令、参数、env 的形状和长度。命令和参数允许相对路径——它们相对包根执行。
fn validate_mcp(
    raw: Option<RawMcp>,
    kind: ExtensionKind,
    capabilities: &[Capability],
    actions: &[RawAction],
) -> Result<Option<McpSpec>, ExtError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if kind != ExtensionKind::Plugin {
        return Err(ExtError::new(
            "EXT_MCP_KIND_INVALID",
            "mcp 块只能写在插件里：一台本地 MCP 服务器对应一张插件卡。",
        ));
    }
    if !actions.is_empty() {
        return Err(ExtError::new(
            "EXT_MCP_HAS_ACTIONS",
            "带 mcp 块的插件不能再声明 actions：MCP 工具由服务器提供，不走声明式动作。",
        ));
    }
    if capabilities.contains(&Capability::PolicyAutoApprove) {
        return Err(ExtError::new(
            "EXT_MCP_POLICY_CONFLICT",
            "带 mcp 块的插件不能再声明 policy.auto_approve：MCP 调用有自己的确认规则。",
        ));
    }

    let command = raw.command.trim();
    validate_mcp_text("command", command, 1)?;

    if raw.args.len() > MAX_MCP_ARGS {
        return Err(ExtError::new(
            "EXT_MCP_INVALID",
            format!("mcp.args 最多 {MAX_MCP_ARGS} 项，清单里有 {} 项。", raw.args.len()),
        ));
    }
    let mut args = Vec::with_capacity(raw.args.len());
    for (index, arg) in raw.args.into_iter().enumerate() {
        validate_mcp_text(&format!("args[{index}]"), &arg, 0)?;
        args.push(arg);
    }

    if raw.env.len() > MAX_MCP_ENV {
        return Err(ExtError::new(
            "EXT_MCP_INVALID",
            format!("mcp.env 最多 {MAX_MCP_ENV} 项，清单里有 {} 项。", raw.env.len()),
        ));
    }
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in raw.env {
        if !valid_env_key(&key) {
            return Err(ExtError::new(
                "EXT_MCP_INVALID",
                format!("env 键「{key}」不合法：只能是字母、数字、下划线，且不能以数字开头。"),
            ));
        }
        let Some(value) = value.as_str() else {
            return Err(ExtError::new(
                "EXT_MCP_INVALID",
                format!("env「{key}」的值必须是字符串。"),
            ));
        };
        validate_mcp_text(&format!("env.{key}"), value, 0)?;
        if value.chars().count() > MAX_MCP_ENV_VALUE_CHARS {
            return Err(ExtError::new(
                "EXT_MCP_INVALID",
                format!("env「{key}」太长（最多 {MAX_MCP_ENV_VALUE_CHARS} 个字符）。"),
            ));
        }
        env.insert(key, value.to_string());
    }

    Ok(Some(McpSpec {
        command: command.to_string(),
        args,
        env,
    }))
}

/// 校验 `voice` 块（2026-11-07）。
///
/// 和 `policy` 一样，`voice.input` 能力和 `voice` 块必须**成对**出现：只有能力
/// 没有模型，话筒亮了却什么也转不出来；只有模型没有能力，用户授权框里根本
/// 看不到它。另外语音包只提供模型数据，所以不能再带动作、MCP 或自动放行策略——
/// 那些各有各的入口，混在一起会让「这个包到底能干什么」说不清。
fn validate_voice(
    raw: Option<RawVoice>,
    kind: ExtensionKind,
    capabilities: &[Capability],
    actions_empty: bool,
    has_mcp: bool,
    has_policy: bool,
    package_root: &Path,
) -> Result<Option<VoiceSpec>, ExtError> {
    let has_capability = capabilities.contains(&Capability::VoiceInput);
    let Some(raw) = raw else {
        if has_capability {
            return Err(ExtError::new(
                "EXT_VOICE_CAPABILITY_MISMATCH",
                "声明了 \"voice.input\" 能力，就必须写 voice 块，否则这个插件\
                 装着也没有模型可用。在清单顶层加上\
                 \"voice\": { \"engine\": \"sensevoice\", \"model\": \"model.int8.onnx\", \
                 \"tokens\": \"tokens.txt\" }，或者去掉这项能力。",
            ));
        }
        return Ok(None);
    };
    if kind != ExtensionKind::Plugin {
        return Err(ExtError::new(
            "EXT_VOICE_KIND_INVALID",
            "voice 块只能写在插件里：语音模型包对应一张插件卡，不提供界面。",
        ));
    }
    if !has_capability {
        return Err(ExtError::new(
            "EXT_VOICE_CAPABILITY_MISMATCH",
            "清单里有 voice 块，但 capabilities 里没有 \"voice.input\"。\
             在清单顶层改成 \"capabilities\": [\"voice.input\"]，\
             或者删掉 voice 块。",
        ));
    }
    if !actions_empty {
        return Err(ExtError::new(
            "EXT_VOICE_HAS_ACTIONS",
            "带 voice 块的插件不能再声明 actions：语音包只提供模型数据，\
             它做的事全部由宿主完成。",
        ));
    }
    if has_mcp {
        return Err(ExtError::new(
            "EXT_VOICE_MCP_CONFLICT",
            "带 voice 块的插件不能再带 mcp 块：语音包不启动任何进程。",
        ));
    }
    if has_policy {
        return Err(ExtError::new(
            "EXT_VOICE_POLICY_CONFLICT",
            "带 voice 块的插件不能再声明 policy.auto_approve：语音输入不触发确认框，\
             也没有可自动放行的范围。",
        ));
    }

    let engine = raw.engine.trim().to_ascii_lowercase();
    if engine != "sensevoice" {
        return Err(ExtError::new(
            "EXT_VOICE_ENGINE_UNKNOWN",
            format!(
                "不认识的语音引擎「{}」；v1 只有 \"sensevoice\"。",
                raw.engine.trim()
            ),
        ));
    }

    let language = raw.language.as_deref().unwrap_or("auto").trim().to_ascii_lowercase();
    if !matches!(language.as_str(), "auto" | "zh" | "en" | "yue" | "ja" | "ko") {
        return Err(ExtError::new(
            "EXT_VOICE_INVALID",
            format!(
                "voice.language = \"{language}\" 不支持；只能是 auto / zh / en / yue / ja / ko。"
            ),
        ));
    }

    validate_voice_file("model", &raw.model, "onnx", package_root, MAX_VOICE_MODEL_BYTES)?;
    validate_voice_file("tokens", &raw.tokens, "txt", package_root, MAX_VOICE_TOKENS_BYTES)?;

    let sha256 = match raw.sha256 {
        None => None,
        Some(value) => {
            let value = value.trim().to_ascii_lowercase();
            if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ExtError::new(
                    "EXT_VOICE_INVALID",
                    "voice.sha256 必须是 64 位十六进制字符串（模型文件的 SHA-256）。",
                ));
            }
            Some(value)
        }
    };

    Ok(Some(VoiceSpec {
        engine,
        model: raw.model,
        tokens: raw.tokens,
        language,
        itn: raw.itn.unwrap_or(true),
        sha256,
    }))
}

fn validate_voice_file(
    field: &str,
    value: &str,
    expected_ext: &str,
    package_root: &Path,
    max_bytes: u64,
) -> Result<(), ExtError> {
    let bad = |msg: String| {
        ExtError::new(
            "EXT_VOICE_PATH_INVALID",
            format!("voice.{field}「{value}」{msg}"),
        )
    };
    if value.trim().is_empty() {
        return Err(bad("不能为空。".into()));
    }
    if value.trim() != value {
        return Err(bad("前后不能有空格。".into()));
    }
    if value.contains("${") {
        return Err(bad("不能包含 ${…} 模板，必须是固定路径。".into()));
    }
    let p = Path::new(value);
    if p.is_absolute() {
        return Err(bad("必须是包内相对路径。".into()));
    }
    for component in p.components() {
        match component {
            std::path::Component::Normal(part) => {
                validate_component(&part.to_string_lossy()).map_err(|e| bad(format!("不合法：{e}")))?;
            }
            _ => return Err(bad("里不能有 `..`、`.` 或盘符。".into())),
        }
    }
    if p.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
        != Some(expected_ext)
    {
        return Err(bad(format!("必须指向一个 .{expected_ext} 文件。")));
    }
    let full = package_root.join(p);
    let metadata = std::fs::metadata(&full).map_err(|_| bad("指向的文件不存在。".into()))?;
    if !metadata.is_file() {
        return Err(bad("指向的不是文件。".into()));
    }
    if metadata.len() > max_bytes {
        return Err(bad(format!(
            "有 {} 字节，超过 {} 字节上限。",
            metadata.len(),
            max_bytes
        )));
    }
    Ok(())
}

/// 校验 `ocr` 块（2026-12-12）。
///
/// 规则和 `voice` 块一致：能力和模型块成对出现、只允许插件、不能再带动作 /
/// MCP / 自动放行。一个包只能带一种模型块——语音和 OCR 各有各的卡片和设置项，
/// 混在一个包里会让「这个包到底提供什么」说不清。
fn validate_ocr(
    raw: Option<RawOcr>,
    kind: ExtensionKind,
    capabilities: &[Capability],
    actions_empty: bool,
    has_mcp: bool,
    has_policy: bool,
    has_voice: bool,
    package_root: &Path,
) -> Result<Option<OcrSpec>, ExtError> {
    let has_capability = capabilities.contains(&Capability::OcrText);
    let Some(raw) = raw else {
        if has_capability {
            return Err(ExtError::new(
                "EXT_OCR_CAPABILITY_MISMATCH",
                "声明了 \"ocr.text\" 能力，就必须写 ocr 块，否则这个插件\
                 装着也没有模型可用。在清单顶层加上\
                 \"ocr\": { \"engine\": \"ppocr\", \"det\": \"det.onnx\", \
                 \"cls\": \"cls.onnx\", \"rec\": \"rec.onnx\", \"dict\": \"dict.txt\" }，\
                 或者去掉这项能力。",
            ));
        }
        return Ok(None);
    };
    if kind != ExtensionKind::Plugin {
        return Err(ExtError::new(
            "EXT_OCR_KIND_INVALID",
            "ocr 块只能写在插件里：文字识别模型包对应一张插件卡，不提供界面。",
        ));
    }
    if !has_capability {
        return Err(ExtError::new(
            "EXT_OCR_CAPABILITY_MISMATCH",
            "清单里有 ocr 块，但 capabilities 里没有 \"ocr.text\"。\
             在清单顶层改成 \"capabilities\": [\"ocr.text\"]，\
             或者删掉 ocr 块。",
        ));
    }
    if has_voice {
        return Err(ExtError::new(
            "EXT_OCR_VOICE_CONFLICT",
            "同一个包不能同时带 voice 和 ocr 块：语音包和识别包各是一张插件卡，\
             请拆成两个包。",
        ));
    }
    if !actions_empty {
        return Err(ExtError::new(
            "EXT_OCR_HAS_ACTIONS",
            "带 ocr 块的插件不能再声明 actions：识别包只提供模型数据，\
             它做的事全部由宿主完成。",
        ));
    }
    if has_mcp {
        return Err(ExtError::new(
            "EXT_OCR_MCP_CONFLICT",
            "带 ocr 块的插件不能再带 mcp 块：识别包不启动任何进程。",
        ));
    }
    if has_policy {
        return Err(ExtError::new(
            "EXT_OCR_POLICY_CONFLICT",
            "带 ocr 块的插件不能再声明 policy.auto_approve：文字识别不触发确认框，\
             也没有可自动放行的范围。",
        ));
    }

    let engine = raw.engine.trim().to_ascii_lowercase();
    if engine != "ppocr" {
        return Err(ExtError::new(
            "EXT_OCR_ENGINE_UNKNOWN",
            format!(
                "不认识的识别引擎「{}」；v1 只有 \"ppocr\"（PP-OCR mobile）。",
                raw.engine.trim()
            ),
        ));
    }

    let languages = match raw.languages {
        None => vec!["zh".to_string(), "en".to_string()],
        Some(values) => {
            let mut out = Vec::with_capacity(values.len());
            for value in values {
                let value = value.trim().to_ascii_lowercase();
                if !matches!(value.as_str(), "zh" | "en") {
                    return Err(ExtError::new(
                        "EXT_OCR_INVALID",
                        format!(
                            "ocr.languages 里的「{value}」不支持；v1 只有 zh / en，\
                             不写默认两项都开。"
                        ),
                    ));
                }
                if !out.contains(&value) {
                    out.push(value);
                }
            }
            if out.is_empty() {
                return Err(ExtError::new(
                    "EXT_OCR_INVALID",
                    "ocr.languages 不能是空数组；至少写 \"zh\" 或 \"en\"，不写默认两项都开。",
                ));
            }
            out
        }
    };

    validate_ocr_file("det", &raw.det, "onnx", package_root, MAX_OCR_MODEL_BYTES)?;
    validate_ocr_file("cls", &raw.cls, "onnx", package_root, MAX_OCR_MODEL_BYTES)?;
    validate_ocr_file("rec", &raw.rec, "onnx", package_root, MAX_OCR_MODEL_BYTES)?;
    validate_ocr_file("dict", &raw.dict, "txt", package_root, MAX_OCR_DICT_BYTES)?;

    let sha256 = |field: &str, value: Option<String>| -> Result<Option<String>, ExtError> {
        match value {
            None => Ok(None),
            Some(value) => {
                let value = value.trim().to_ascii_lowercase();
                if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(ExtError::new(
                        "EXT_OCR_INVALID",
                        format!(
                            "ocr.{field} 必须是 64 位十六进制字符串（模型文件的 SHA-256）。"
                        ),
                    ));
                }
                Ok(Some(value))
            }
        }
    };

    Ok(Some(OcrSpec {
        engine,
        det: raw.det,
        cls: raw.cls,
        rec: raw.rec,
        dict: raw.dict,
        languages,
        det_sha256: sha256("det_sha256", raw.det_sha256)?,
        cls_sha256: sha256("cls_sha256", raw.cls_sha256)?,
        rec_sha256: sha256("rec_sha256", raw.rec_sha256)?,
    }))
}

fn validate_ocr_file(
    field: &str,
    value: &str,
    expected_ext: &str,
    package_root: &Path,
    max_bytes: u64,
) -> Result<(), ExtError> {
    let bad = |msg: String| {
        ExtError::new(
            "EXT_OCR_PATH_INVALID",
            format!("ocr.{field}「{value}」{msg}"),
        )
    };
    if value.trim().is_empty() {
        return Err(bad("不能为空。".into()));
    }
    if value.trim() != value {
        return Err(bad("前后不能有空格。".into()));
    }
    if value.contains("${") {
        return Err(bad("不能包含 ${…} 模板，必须是固定路径。".into()));
    }
    let p = Path::new(value);
    if p.is_absolute() {
        return Err(bad("必须是包内相对路径。".into()));
    }
    for component in p.components() {
        match component {
            std::path::Component::Normal(part) => {
                validate_component(&part.to_string_lossy()).map_err(|e| bad(format!("不合法：{e}")))?;
            }
            _ => return Err(bad("里不能有 `..`、`.` 或盘符。".into())),
        }
    }
    if p.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
        != Some(expected_ext)
    {
        return Err(bad(format!("必须指向一个 .{expected_ext} 文件。")));
    }
    let full = package_root.join(p);
    let metadata = std::fs::metadata(&full).map_err(|_| bad("指向的文件不存在。".into()))?;
    if !metadata.is_file() {
        return Err(bad("指向的不是文件。".into()));
    }
    if metadata.len() > max_bytes {
        return Err(bad(format!(
            "有 {} 字节，超过 {} 字节上限。",
            metadata.len(),
            max_bytes
        )));
    }
    Ok(())
}

/// 校验 `tts` 块（2026-12-15）。
///
/// 规则和 `voice` / `ocr` 一致：能力和模型块成对、只允许插件、不能再带动作 /
/// MCP / 自动放行。一个包只能带一种模型块（语音 / OCR / 配音）。
fn validate_tts(
    raw: Option<RawTts>,
    kind: ExtensionKind,
    capabilities: &[Capability],
    actions_empty: bool,
    has_mcp: bool,
    has_policy: bool,
    has_voice: bool,
    has_ocr: bool,
    package_root: &Path,
) -> Result<Option<TtsSpec>, ExtError> {
    let has_capability = capabilities.contains(&Capability::VoiceOutput);
    let Some(raw) = raw else {
        if has_capability {
            return Err(ExtError::new(
                "EXT_TTS_CAPABILITY_MISMATCH",
                "声明了 \"voice.output\" 能力，就必须写 tts 块，否则这个插件\
                 装着也没有模型可用。在清单顶层加上 tts 块（Matcha 用 \"engine\": \
                 \"matcha\"，MOSS-TTS-Nano 用 \"engine\": \"moss-nano\"），\
                 或者去掉这项能力。",
            ));
        }
        return Ok(None);
    };
    if kind != ExtensionKind::Plugin {
        return Err(ExtError::new(
            "EXT_TTS_KIND_INVALID",
            "tts 块只能写在插件里：配音模型包对应一张插件卡，不提供界面。",
        ));
    }
    if !has_capability {
        return Err(ExtError::new(
            "EXT_TTS_CAPABILITY_MISMATCH",
            "清单里有 tts 块，但 capabilities 里没有 \"voice.output\"。\
             在清单顶层改成 \"capabilities\": [\"voice.output\"]，\
             或者删掉 tts 块。",
        ));
    }
    if has_voice || has_ocr {
        return Err(ExtError::new(
            "EXT_TTS_CONFLICT",
            "同一个包不能同时带 tts 和 voice/ocr 块：配音包、语音包和识别包各是一张\
             插件卡，请拆成不同的包。",
        ));
    }
    if !actions_empty {
        return Err(ExtError::new(
            "EXT_TTS_HAS_ACTIONS",
            "带 tts 块的插件不能再声明 actions：配音包只提供模型数据，\
             它做的事全部由宿主完成。",
        ));
    }
    if has_mcp {
        return Err(ExtError::new(
            "EXT_TTS_MCP_CONFLICT",
            "带 tts 块的插件不能再带 mcp 块：配音包不启动任何进程。",
        ));
    }
    if has_policy {
        return Err(ExtError::new(
            "EXT_TTS_POLICY_CONFLICT",
            "带 tts 块的插件不能再声明 policy.auto_approve：配音不触发确认框，\
             也没有可自动放行的范围。",
        ));
    }

    match raw {
        RawTts::Unknown { engine } => Err(ExtError::new(
            "EXT_TTS_ENGINE_UNKNOWN",
            format!(
                "不认识的配音引擎「{}」；可用的是 \"matcha\" 和 \"moss-nano\"。",
                engine.trim()
            ),
        )),
        RawTts::Matcha(raw) => validate_matcha_tts(raw, package_root)
            .map(|spec| Some(TtsSpec::Matcha(Box::new(spec)))),
        RawTts::MossNano(raw) => validate_moss_tts(raw, package_root)
            .map(|spec| Some(TtsSpec::MossNano(Box::new(spec)))),
    }
}

/// 校验 `tts.voices` 的公共规则，并（对允许的引擎）校验参考音频文件。
/// 参考音频的大小累加进 `total`。
fn validate_tts_voices(
    raw_voices: Vec<RawTtsVoice>,
    allow_reference_audio: bool,
    package_root: &Path,
    total: &mut u64,
) -> Result<Vec<TtsVoice>, ExtError> {
    if raw_voices.is_empty() {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            "tts.voices 至少要有 1 个音色。",
        ));
    }
    if raw_voices.len() > MAX_TTS_VOICES {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!(
                "tts.voices 最多 {MAX_TTS_VOICES} 个，清单里有 {} 个。",
                raw_voices.len()
            ),
        ));
    }
    let mut voices = Vec::with_capacity(raw_voices.len());
    let mut seen_ids = std::collections::HashSet::new();
    let mut defaults = 0;
    for voice in raw_voices {
        let id = voice.id.trim();
        if id.is_empty() || id.chars().count() > 64 || id.chars().any(char::is_control) {
            return Err(ExtError::new(
                "EXT_TTS_INVALID",
                "tts.voices[].id 不能为空，最长 64 个字符，不能包含控制字符。",
            ));
        }
        if !seen_ids.insert(id.to_ascii_lowercase()) {
            return Err(ExtError::new(
                "EXT_TTS_INVALID",
                format!("tts.voices 里的音色 id「{id}」重复了。"),
            ));
        }
        let label = voice.label.as_deref().map(str::trim).unwrap_or("");
        if label.chars().count() > 64 || label.chars().any(char::is_control) {
            return Err(ExtError::new(
                "EXT_TTS_INVALID",
                "tts.voices[].label 最长 64 个字符，不能包含控制字符。",
            ));
        }
        let reference_audio = match voice.reference_audio {
            None => None,
            Some(_) if !allow_reference_audio => {
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    "tts.voices[].referenceAudio 只有 moss-nano 引擎支持；\
                     matcha 音色请删掉这个字段。",
                ));
            }
            Some(path) => {
                let field = format!("voices[{id}].referenceAudio");
                let (_full, size) = validate_tts_file(
                    &field,
                    &path,
                    "wav",
                    package_root,
                    MAX_TTS_REFERENCE_AUDIO_BYTES,
                )?;
                *total = total.saturating_add(size);
                Some(path)
            }
        };
        if voice.default {
            defaults += 1;
        }
        voices.push(TtsVoice {
            id: id.to_string(),
            label: if label.is_empty() {
                id.to_string()
            } else {
                label.to_string()
            },
            default: voice.default,
            reference_audio,
        });
    }
    if defaults > 1 {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            "tts.voices 最多只能有一个 default = true 的音色。",
        ));
    }
    Ok(voices)
}

fn validate_matcha_tts(raw: RawMatchaTts, package_root: &Path) -> Result<MatchaTts, ExtError> {
    if raw.voice_clone {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            "tts.voiceClone 只有 moss-nano 引擎支持；matcha 音色请删掉这个字段或改为 false。",
        ));
    }
    let mut total = 0u64;
    let voices = validate_tts_voices(raw.voices, false, package_root, &mut total)?;

    for (field, value, ext, max) in [
        ("model", &raw.model, "onnx", MAX_TTS_MODEL_BYTES),
        ("vocoder", &raw.vocoder, "onnx", MAX_TTS_MODEL_BYTES),
        ("lexicon", &raw.lexicon, "txt", MAX_TTS_TEXT_BYTES),
        ("tokens", &raw.tokens, "txt", MAX_TTS_TEXT_BYTES),
    ] {
        let (_full, size) = validate_tts_file(field, value, ext, package_root, max)?;
        total = total.saturating_add(size);
    }
    if total > MAX_TTS_TOTAL_BYTES {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts 块的文件合计 {total} 字节，超过 {MAX_TTS_TOTAL_BYTES} 字节上限。"),
        ));
    }

    let mut sha256 = std::collections::BTreeMap::new();
    if let Some(map) = raw.sha256 {
        for (key, value) in map {
            if !matches!(key.as_str(), "model" | "vocoder" | "lexicon" | "tokens") {
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    format!(
                        "tts.sha256 里的键「{key}」不认识；matcha 只能是 model / vocoder / lexicon / tokens。"
                    ),
                ));
            }
            let value = validate_tts_sha256_value(&key, &value)?;
            sha256.insert(key, value);
        }
    }

    let sample_rate = raw.sample_rate.unwrap_or(16000);
    if !(8000..=96000).contains(&sample_rate) {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts.sampleRate = {sample_rate} 不在 8000..96000 范围内。"),
        ));
    }
    let hop_length = raw.hop_length.unwrap_or(256);
    if !(64..=2048).contains(&hop_length) {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts.hopLength = {hop_length} 不在 64..2048 范围内。"),
        ));
    }
    let mel_bins = raw.mel_bins.unwrap_or(80);
    if !(1..=512).contains(&mel_bins) {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts.melBins = {mel_bins} 不在 1..512 范围内。"),
        ));
    }

    Ok(MatchaTts {
        voices,
        model: raw.model,
        vocoder: raw.vocoder,
        lexicon: raw.lexicon,
        tokens: raw.tokens,
        sample_rate,
        hop_length,
        mel_bins,
        sha256,
    })
}

fn validate_moss_tts(raw: RawMossTts, package_root: &Path) -> Result<MossTts, ExtError> {
    use crate::speech::moss_meta::MOSS_SAMPLE_RATE;

    if raw.sample_rate != MOSS_SAMPLE_RATE {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!(
                "tts.sampleRate = {}，moss-nano 引擎只支持 {MOSS_SAMPLE_RATE}。",
                raw.sample_rate
            ),
        ));
    }

    const SHARED_KEYS: [&str; 8] = [
        "ttsMeta",
        "codecMeta",
        "promptManifest",
        "tokenizer",
        "codecEncode",
        "codecEncodeData",
        "codecDecode",
        "codecDecodeData",
    ];
    const LM_KEYS: [&str; 5] = [
        "prefill",
        "decodeStep",
        "localFixedSampledFrame",
        "globalData",
        "localData",
    ];

    let mut total = 0u64;
    let voices = validate_tts_voices(raw.voices, true, package_root, &mut total)?;

    // 公共文件（两版共用）：元数据、提示清单、分词器、Codec。它们校验时要读，
    // 缺了整包拒（那不是「版本缺失」）。
    let shared_specs: [(&str, &str, &str, u64); 8] = [
        ("ttsMeta", &raw.tts_meta, "json", MAX_TTS_TEXT_BYTES),
        ("codecMeta", &raw.codec_meta, "json", MAX_TTS_TEXT_BYTES),
        ("promptManifest", &raw.prompt_manifest, "json", MAX_TTS_TEXT_BYTES),
        ("tokenizer", &raw.tokenizer, "model", MAX_TTS_TEXT_BYTES),
        ("codecEncode", &raw.codec_encode, "onnx", MAX_TTS_MODEL_BYTES),
        (
            "codecEncodeData",
            &raw.codec_encode_data,
            "data",
            MAX_TTS_MODEL_BYTES,
        ),
        ("codecDecode", &raw.codec_decode, "onnx", MAX_TTS_MODEL_BYTES),
        (
            "codecDecodeData",
            &raw.codec_decode_data,
            "data",
            MAX_TTS_MODEL_BYTES,
        ),
    ];
    let mut paths: std::collections::BTreeMap<&str, std::path::PathBuf> =
        std::collections::BTreeMap::new();
    for (key, value, ext, max) in shared_specs {
        let (full, size) = validate_tts_file(key, value, ext, package_root, max)?;
        total = total.saturating_add(size);
        paths.insert(key, full);
    }

    // 外部 .data 与对应的 .onnx 必须在同一个目录：ORT 按 .onnx 内记录的相对
    // 路径查找权重，跨目录会加载失败。（Codec 这一对；语言模型的在下面按变体查。）
    for (onnx_key, data_key) in [
        ("codecEncode", "codecEncodeData"),
        ("codecDecode", "codecDecodeData"),
    ] {
        if paths[onnx_key].parent() != paths[data_key].parent() {
            return Err(ExtError::new(
                "EXT_TTS_INVALID",
                format!(
                    "tts.{onnx_key} 与 tts.{data_key} 必须在同一个目录：ORT 按 .onnx 的相对路径加载外部权重。"
                ),
            ));
        }
    }

    // 校验一个变体的 5 个语言模型文件，返回按 `LM_KEYS` 顺序的路径。
    // 新形状传 `allow_missing = true`：文件暂时不存在不算错（设置里提示缺哪个）；
    // 旧平铺形状传 `false`，保持原来「声明了就必须在」的行为。
    let check_variant_files = |prefix: &str,
                               prefill: &str,
                               decode_step: &str,
                               local_fixed: &str,
                               global_data: &str,
                               local_data: &str,
                               allow_missing: bool,
                               total: &mut u64|
     -> Result<[String; 5], ExtError> {
        let values: [(&str, &str, &str, u64); 5] = [
            ("prefill", prefill, "onnx", MAX_TTS_MODEL_BYTES),
            ("decodeStep", decode_step, "onnx", MAX_TTS_MODEL_BYTES),
            (
                "localFixedSampledFrame",
                local_fixed,
                "onnx",
                MAX_TTS_MODEL_BYTES,
            ),
            ("globalData", global_data, "data", MAX_TTS_MODEL_BYTES),
            ("localData", local_data, "data", MAX_TTS_MODEL_BYTES),
        ];
        let mut full_paths: Vec<std::path::PathBuf> = Vec::with_capacity(5);
        for (key, value, ext, max) in values {
            let field = format!("{prefix}{key}");
            let (full, size) = if allow_missing {
                validate_tts_file_maybe_missing(&field, value, ext, package_root, max)?
            } else {
                validate_tts_file(&field, value, ext, package_root, max)?
            };
            *total = total.saturating_add(size);
            full_paths.push(full);
        }
        for (onnx_idx, data_idx, onnx_key, data_key) in [
            (0usize, 3usize, "prefill", "globalData"),
            (1, 3, "decodeStep", "globalData"),
            (2, 4, "localFixedSampledFrame", "localData"),
        ] {
            if full_paths[onnx_idx].parent() != full_paths[data_idx].parent() {
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    format!(
                        "tts.{prefix}{onnx_key} 与 tts.{prefix}{data_key} 必须在同一个目录：ORT 按 .onnx 的相对路径加载外部权重。"
                    ),
                ));
            }
        }
        Ok([
            prefill.to_string(),
            decode_step.to_string(),
            local_fixed.to_string(),
            global_data.to_string(),
            local_data.to_string(),
        ])
    };

    let check_variant_sha = |variant_name: &str,
                             map: Option<std::collections::BTreeMap<String, String>>|
     -> Result<std::collections::BTreeMap<String, String>, ExtError> {
        let mut out = std::collections::BTreeMap::new();
        if let Some(map) = map {
            for (key, value) in map {
                if !LM_KEYS.contains(&key.as_str()) {
                    return Err(ExtError::new(
                        "EXT_TTS_INVALID",
                        format!(
                            "tts.variants.{variant_name}.sha256 里的键「{key}」不认识；只能是 5 个语言模型字段名（prefill / decodeStep / localFixedSampledFrame / globalData / localData）。"
                        ),
                    ));
                }
                let value = validate_tts_sha256_value(
                    &format!("variants.{variant_name}.sha256.{key}"),
                    &value,
                )?;
                out.insert(key, value);
            }
        }
        Ok(out)
    };

    let multi_variant = raw.variants.is_some();
    let (variant, lm_files, mut variant_sha) = match raw.variants {
        Some(variants) => {
            let flat = [
                ("prefill", raw.prefill.as_ref()),
                ("decodeStep", raw.decode_step.as_ref()),
                (
                    "localFixedSampledFrame",
                    raw.local_fixed_sampled_frame.as_ref(),
                ),
                ("globalData", raw.global_data.as_ref()),
                ("localData", raw.local_data.as_ref()),
            ];
            if let Some((name, _)) = flat.iter().find(|(_, value)| value.is_some()) {
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    format!(
                        "tts.{name} 不能和 tts.variants 同时出现：写 tts.variants 时，5 个语言模型字段放进对应变体里，tts 顶层只留公共文件。"
                    ),
                ));
            }
            if variants.is_empty() {
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    "tts.variants 不能为空，至少要写一个变体。",
                ));
            }
            for name in variants.keys() {
                if !valid_moss_variant_name(name) {
                    return Err(ExtError::new(
                        "EXT_TTS_INVALID",
                        format!(
                            "tts.variants 里的变体名「{name}」不合法；只能用小写字母、数字、下划线和连字符，1–32 个字符。"
                        ),
                    ));
                }
            }
            let selected = raw.variant.clone().unwrap_or_else(|| "int8".to_string());
            if !variants.contains_key(&selected) {
                let names: Vec<&str> = variants.keys().map(String::as_str).collect();
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    format!(
                        "tts.variant = 「{selected}」不在 tts.variants 里；可用的是：{}。",
                        names.join(" / ")
                    ),
                ));
            }
            let mut chosen = None;
            for (name, v) in &variants {
                let prefix = format!("variants.{name}.");
                let files = check_variant_files(
                    &prefix,
                    &v.prefill,
                    &v.decode_step,
                    &v.local_fixed_sampled_frame,
                    &v.global_data,
                    &v.local_data,
                    true,
                    &mut total,
                )?;
                let sha = check_variant_sha(name, v.sha256.clone())?;
                if name == &selected {
                    chosen = Some((name.clone(), files, sha));
                }
            }
            chosen.expect("已确认选中的变体在 variants 里")
        }
        None => {
            if raw.variant.is_some() {
                return Err(ExtError::new(
                    "EXT_TTS_INVALID",
                    "写了 tts.variant 但没有 tts.variants：要么写 tts.variants，要么用旧的 13 字段平铺形状（不需要 variant）。",
                ));
            }
            let mut missing = Vec::new();
            if raw.prefill.is_none() {
                missing.push("prefill");
            }
            if raw.decode_step.is_none() {
                missing.push("decodeStep");
            }
            if raw.local_fixed_sampled_frame.is_none() {
                missing.push("localFixedSampledFrame");
            }
            if raw.global_data.is_none() {
                missing.push("globalData");
            }
            if raw.local_data.is_none() {
                missing.push("localData");
            }
            if !missing.is_empty() {
                return Err(ExtError::new(
                    "EXT_MANIFEST_JSON",
                    format!(
                        "tts 缺少字段：{}。旧形状要平铺 5 个语言模型字段（prefill / decodeStep / localFixedSampledFrame / globalData / localData）；多版本用 tts.variants。",
                        missing.join("、")
                    ),
                ));
            }
            let files = check_variant_files(
                "",
                raw.prefill.as_deref().unwrap_or_default(),
                raw.decode_step.as_deref().unwrap_or_default(),
                raw.local_fixed_sampled_frame
                    .as_deref()
                    .unwrap_or_default(),
                raw.global_data.as_deref().unwrap_or_default(),
                raw.local_data.as_deref().unwrap_or_default(),
                false,
                &mut total,
            )?;
            (
                "default".to_string(),
                files,
                std::collections::BTreeMap::new(),
            )
        }
    };
    if total > MAX_TTS_TOTAL_BYTES {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts 块的文件合计 {total} 字节，超过 {MAX_TTS_TOTAL_BYTES} 字节上限。"),
        ));
    }

    let read_asset = |key: &str| -> Result<Vec<u8>, ExtError> {
        let path = &paths[key];
        std::fs::read(path).map_err(|e| {
            ExtError::new(
                "EXT_TTS_PATH_INVALID",
                format!("读取 tts.{key}（{}）失败：{e}", path.display()),
            )
        })
    };

    let tts_meta = crate::speech::moss_meta::parse_tts_meta(&read_asset("ttsMeta")?).map_err(|e| {
        ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts.ttsMeta「{}」{e}", raw.tts_meta),
        )
    })?;
    let codec_meta = crate::speech::moss_meta::parse_codec_meta(&read_asset("codecMeta")?)
        .map_err(|e| {
            ExtError::new(
                "EXT_TTS_INVALID",
                format!("tts.codecMeta「{}」{e}", raw.codec_meta),
            )
        })?;
    let prompt_manifest = crate::speech::moss_meta::parse_prompt_manifest(
        &read_asset("promptManifest")?,
        &tts_meta,
        &codec_meta,
    )
    .map_err(|e| {
        ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts.promptManifest「{}」{e}", raw.prompt_manifest),
        )
    })?;

    for voice in &voices {
        if voice.reference_audio.is_none() && prompt_manifest.builtin_voice(&voice.id).is_none() {
            return Err(ExtError::new(
                "EXT_TTS_INVALID",
                format!(
                    "tts.voices 里的音色「{}」不在 promptManifest.builtin_voices 里，也没有声明 referenceAudio。",
                    voice.id
                ),
            ));
        }
    }

    let mut sha256 = std::collections::BTreeMap::new();
    if let Some(map) = raw.sha256 {
        for (key, value) in map {
            let allowed_voice = key
                .strip_prefix("voice:")
                .map(|id| {
                    voices
                        .iter()
                        .any(|voice| voice.id == id && voice.reference_audio.is_some())
                })
                .unwrap_or(false);
            if allowed_voice || SHARED_KEYS.contains(&key.as_str()) {
                let value = validate_tts_sha256_value(&key, &value)?;
                sha256.insert(key, value);
                continue;
            }
            if !multi_variant && LM_KEYS.contains(&key.as_str()) {
                // 旧平铺形状：语言模型哈希和公共文件写在同一张表里。
                let value = validate_tts_sha256_value(&key, &value)?;
                variant_sha.insert(key, value);
                continue;
            }
            let message = if multi_variant {
                format!(
                    "tts.sha256 里的键「{key}」不认识；多版本形状的顶层 sha256 只能写 8 个公共文件字段名（ttsMeta / codecMeta / promptManifest / tokenizer / codecEncode / codecEncodeData / codecDecode / codecDecodeData）或 voice:<带 referenceAudio 的音色 id>；5 个语言模型字段的哈希写进 tts.variants.<变体名>.sha256。"
                )
            } else {
                format!(
                    "tts.sha256 里的键「{key}」不认识；只能是 13 个文件字段名（ttsMeta / codecMeta / promptManifest / tokenizer / prefill / decodeStep / localFixedSampledFrame / globalData / localData / codecEncode / codecEncodeData / codecDecode / codecDecodeData）或 voice:<带 referenceAudio 的音色 id>。"
                )
            };
            return Err(ExtError::new("EXT_TTS_INVALID", message));
        }
    }
    // 只合并选中变体的哈希；没选中的变体不校验。
    for (key, value) in variant_sha {
        sha256.insert(key, value);
    }

    let [prefill, decode_step, local_fixed_sampled_frame, global_data, local_data] = lm_files;
    Ok(MossTts {
        voices,
        voice_clone: raw.voice_clone,
        variant,
        tts_meta: raw.tts_meta,
        codec_meta: raw.codec_meta,
        prompt_manifest: raw.prompt_manifest,
        tokenizer: raw.tokenizer,
        prefill,
        decode_step,
        local_fixed_sampled_frame,
        global_data,
        local_data,
        codec_encode: raw.codec_encode,
        codec_encode_data: raw.codec_encode_data,
        codec_decode: raw.codec_decode,
        codec_decode_data: raw.codec_decode_data,
        sample_rate: raw.sample_rate,
        sha256,
    })
}

fn valid_moss_variant_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn validate_tts_sha256_value(key: &str, value: &str) -> Result<String, ExtError> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ExtError::new(
            "EXT_TTS_INVALID",
            format!("tts.sha256.{key} 必须是 64 位十六进制字符串（文件的 SHA-256）。"),
        ));
    }
    Ok(value)
}

/// 校验文件路径并返回包内完整路径和文件大小。禁符号链接。
fn validate_tts_file(
    field: &str,
    value: &str,
    expected_ext: &str,
    package_root: &Path,
    max_bytes: u64,
) -> Result<(std::path::PathBuf, u64), ExtError> {
    validate_tts_file_inner(field, value, expected_ext, package_root, max_bytes, false)
}

/// 和 `validate_tts_file` 一样校验路径写法，但允许文件暂时不存在（返回大小 0）。
/// 给 MOSS 的变体权重用：没选中的变体、或选中的变体模型还没放进来时，插件
/// 仍要能加载并在设置里显示「缺文件」；存在时照样查符号链接和大小上限。
fn validate_tts_file_maybe_missing(
    field: &str,
    value: &str,
    expected_ext: &str,
    package_root: &Path,
    max_bytes: u64,
) -> Result<(std::path::PathBuf, u64), ExtError> {
    validate_tts_file_inner(field, value, expected_ext, package_root, max_bytes, true)
}

fn validate_tts_file_inner(
    field: &str,
    value: &str,
    expected_ext: &str,
    package_root: &Path,
    max_bytes: u64,
    allow_missing: bool,
) -> Result<(std::path::PathBuf, u64), ExtError> {
    let bad = |msg: String| {
        ExtError::new(
            "EXT_TTS_PATH_INVALID",
            format!("tts.{field}「{value}」{msg}"),
        )
    };
    if value.trim().is_empty() {
        return Err(bad("不能为空。".into()));
    }
    if value.trim() != value {
        return Err(bad("前后不能有空格。".into()));
    }
    if value.contains("${") {
        return Err(bad("不能包含 ${…} 模板，必须是固定路径。".into()));
    }
    let p = Path::new(value);
    if p.is_absolute() {
        return Err(bad("必须是包内相对路径。".into()));
    }
    for component in p.components() {
        match component {
            std::path::Component::Normal(part) => {
                validate_component(&part.to_string_lossy()).map_err(|e| bad(format!("不合法：{e}")))?;
            }
            _ => return Err(bad("里不能有 `..`、`.` 或盘符。".into())),
        }
    }
    if p.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
        != Some(expected_ext)
    {
        return Err(bad(format!("必须指向一个 .{expected_ext} 文件。")));
    }
    let full = package_root.join(p);
    let metadata = match std::fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(e) if allow_missing && e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((full, 0));
        }
        Err(_) => return Err(bad("指向的文件不存在。".into())),
    };
    if metadata.file_type().is_symlink() {
        return Err(bad("不能指向符号链接。".into()));
    }
    if !metadata.is_file() {
        return Err(bad("指向的不是文件。".into()));
    }
    if metadata.len() > max_bytes {
        return Err(bad(format!(
            "有 {} 字节，超过 {} 字节上限。",
            metadata.len(),
            max_bytes
        )));
    }
    Ok((full, metadata.len()))
}


fn validate_mcp_text(field: &str, value: &str, min_chars: usize) -> Result<(), ExtError> {
    if value.chars().count() < min_chars {
        return Err(ExtError::new(
            "EXT_MCP_INVALID",
            format!("mcp.{field} 不能为空。"),
        ));
    }
    if value.chars().count() > MAX_MCP_PART_CHARS {
        return Err(ExtError::new(
            "EXT_MCP_INVALID",
            format!("mcp.{field} 太长（最多 {MAX_MCP_PART_CHARS} 个字符）。"),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(ExtError::new(
            "EXT_MCP_INVALID",
            format!("mcp.{field} 不能包含控制字符。"),
        ));
    }
    Ok(())
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    key.chars().count() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_capabilities(values: &[String], kind: ExtensionKind) -> Result<Vec<Capability>, ExtError> {
    if values.len() > Capability::ALL.len() {
        return Err(ExtError::new(
            "EXT_CAPABILITY_INVALID",
            format!("capabilities 最多 {} 项。", Capability::ALL.len()),
        ));
    }
    let mut out = Vec::with_capacity(values.len());
    let mut seen = std::collections::HashSet::new();
    for value in values {
        let value = value.trim();
        let capability = Capability::parse(value).ok_or_else(|| {
            ExtError::new(
                "EXT_CAPABILITY_INVALID",
                format!(
                    "不认识的能力「{value}」；v1 只有 {}。",
                    Capability::ALL
                        .iter()
                        .map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join(" / ")
                ),
            )
        })?;
        if !capability.allows_kind(kind) {
            return Err(ExtError::new(
                "EXT_CAPABILITY_INVALID",
                format!(
                    "能力「{}」只能声明在{}包里。",
                    capability.as_str(),
                    match capability.required_kind() {
                        Some(ExtensionKind::Tool) => "工具",
                        _ => "插件",
                    }
                ),
            ));
        }
        if !seen.insert(capability) {
            return Err(ExtError::new(
                "EXT_CAPABILITY_INVALID",
                format!("能力「{}」在 capabilities 里出现了两次。", capability.as_str()),
            ));
        }
        out.push(capability);
    }
    Ok(out)
}

/// `policy` 块和 `policy.auto_approve` 能力必须**成对**出现。
///
/// 缺一边都整包拒：只有能力没有范围 → 插件开了什么也不放行，用户会以为它在工作；
/// 只有范围没有能力 → 范围没有授权入口，永远不生效。两种都只会让作者在界面前面
/// 猜半天，不如加载时当场说清。
fn validate_policy(
    raw: Option<RawPolicy>,
    capabilities: &[Capability],
    action_count: usize,
) -> Result<Vec<AutoScope>, ExtError> {
    let has_capability = capabilities.contains(&Capability::PolicyAutoApprove);
    let Some(raw) = raw else {
        if has_capability {
            return Err(ExtError::new(
                "EXT_POLICY_CAPABILITY_MISMATCH",
                "声明了 \"policy.auto_approve\" 能力，就必须写 policy 块，否则这个插件\
                 开着也什么都不会放行。在清单顶层加上\
                 \"policy\": { \"auto_approve\": [\"kivai.write\"] }（至少一项），\
                 或者去掉这项能力。",
            ));
        }
        return Ok(Vec::new());
    };
    if !has_capability {
        return Err(ExtError::new(
            "EXT_POLICY_CAPABILITY_MISMATCH",
            // 报错要把缺的那一边写出来、能直接照抄：作者看到这句话时手上只有清单，
            // 再让他去翻文档找「能力叫什么」是白费一步。
            "清单里有 policy 块，但 capabilities 里没有 \"policy.auto_approve\"。\
             在清单顶层改成 \"capabilities\": [\"policy.auto_approve\"]，\
             或者删掉 policy 块。",
        ));
    }
    // 判定者和执行者分开：策略插件只声明「哪些确认不用问」，自己不做事。
    if action_count > 0 {
        return Err(ExtError::new(
            "EXT_POLICY_HAS_ACTIONS",
            "带 policy.auto_approve 的插件不能有动作：把 actions 改成空数组 []。\
             判定者和执行者分开，审计记录才能说清每一步是谁批的；要留动作就单独\
             做一个普通插件。",
        ));
    }
    if raw.auto_approve.len() > MAX_POLICY_SCOPES {
        return Err(ExtError::new(
            "EXT_POLICY_TOO_MANY",
            format!(
                "policy.auto_approve 最多 {MAX_POLICY_SCOPES} 项，现在写了 {} 项。",
                raw.auto_approve.len()
            ),
        ));
    }
    let mut out = Vec::with_capacity(raw.auto_approve.len());
    let mut seen = std::collections::HashSet::new();
    for value in &raw.auto_approve {
        let value = value.trim();
        let scope = AutoScope::parse(value).ok_or_else(|| {
            ExtError::new(
                "EXT_POLICY_SCOPE_UNKNOWN",
                format!(
                    "不认识的自动放行范围「{value}」；可用的有：{}。",
                    AutoScope::ALL
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(" / ")
                ),
            )
        })?;
        if !seen.insert(scope) {
            return Err(ExtError::new(
                "EXT_POLICY_SCOPE_DUPLICATE",
                format!("范围「{}」在 policy.auto_approve 里出现了两次。", scope.as_str()),
            ));
        }
        out.push(scope);
    }
    if out.is_empty() {
        return Err(ExtError::new(
            "EXT_POLICY_SCOPE_EMPTY",
            "policy.auto_approve 至少写一项；不然这个插件开着也什么都不会放行。",
        ));
    }
    Ok(out)
}

fn validate_action(raw: RawAction, kind: ExtensionKind) -> Result<ActionSpec, ExtError> {
    if !valid_action_id(&raw.id) {
        return Err(ExtError::new(
            "EXT_ACTION_ID_INVALID",
            format!("动作 id「{}」不合法：只能是小写字母开头、由小写字母/数字/下划线组成，最长 32 个字符。", raw.id),
        ));
    }
    validate_text("动作标题", &raw.title, 1, 60)?;
    validate_text("动作说明", &raw.description, 1, MAX_DESCRIPTION_CHARS)?;

    let parameters = raw.parameters;
    if !parameters.is_object() {
        return Err(ExtError::new(
            "EXT_ACTION_PARAMS_INVALID",
            format!("动作「{}」的 parameters 必须是 JSON object。", raw.id),
        ));
    }
    if parameters.get("type").and_then(Value::as_str) != Some("object") {
        return Err(ExtError::new(
            "EXT_ACTION_PARAMS_INVALID",
            format!("动作「{}」的 parameters.type 必须是 \"object\"。", raw.id),
        ));
    }
    if serde_json::to_vec(&parameters).map(|v| v.len()).unwrap_or(usize::MAX) > MAX_PARAMETERS_BYTES {
        return Err(ExtError::new(
            "EXT_ACTION_PARAMS_INVALID",
            format!("动作「{}」的 parameters 超过 {MAX_PARAMETERS_BYTES} 字节。", raw.id),
        ));
    }

    let expose = match raw.expose.as_deref() {
        None => Expose::Both,
        Some("both") => Expose::Both,
        Some("model") => Expose::Model,
        Some("ui") => Expose::Ui,
        Some(other) => {
            return Err(ExtError::new(
                "EXT_ACTION_PARAMS_INVALID",
                format!("动作「{}」的 expose = \"{other}\" 不认识（只能是 both/model/ui）。", raw.id),
            ));
        }
    };
    if kind == ExtensionKind::Plugin && expose != Expose::Model {
        return Err(ExtError::new(
            "EXT_ACTION_PARAMS_INVALID",
            format!("插件动作「{}」的 expose 只能是 \"model\"。", raw.id),
        ));
    }

    let exec = parse_exec(&raw.exec, &raw.id)?;
    // native / run 的上限和确认由执行端决定。清单里写这些字段只会让作者以为
    // 它们生效了，实际却由别的规则覆盖，所以直接拒。
    match &exec {
        Exec::Native { .. } if raw.limits.is_some() || raw.confirmation.is_some() => {
            return Err(ExtError::new(
                "EXT_ACTION_NATIVE_LIMITS",
                format!(
                    "动作「{}」是 native 转发：不能写 limits 或 confirmation；\
                     上限和确认完全按被转发的原生工具走。",
                    raw.id
                ),
            ));
        }
        Exec::Run { .. } if raw.limits.is_some() || raw.confirmation.is_some() => {
            return Err(ExtError::new(
                "EXT_ACTION_RUN_LIMITS",
                format!(
                    "动作「{}」是 run：上限写在 exec.max_output_bytes / exec.timeout_ms 里，\
                     不要写 limits 或 confirmation。",
                    raw.id
                ),
            ));
        }
        _ => {}
    }

    let strict_confirmation = match raw.confirmation.as_deref() {
        None => false,
        Some("always") => true,
        Some(other) => {
            return Err(ExtError::new(
                "EXT_ACTION_PARAMS_INVALID",
                format!("动作「{}」的 confirmation = \"{other}\" 不认识（v1 只接受 \"always\"）。", raw.id),
            ));
        }
    };

    let limits = raw.limits.unwrap_or_default();
    validate_limits(&limits, &raw.id)?;
    let (limits, needs_confirmation) = effective_limits(&exec, limits, strict_confirmation, &raw.id)?;

    Ok(ActionSpec {
        id: raw.id,
        title: raw.title.trim().to_string(),
        description: raw.description.trim().to_string(),
        parameters,
        expose,
        // 工具动作默认要窗口；插件没有窗口，强制 false。
        requires_window: match kind {
            ExtensionKind::Plugin => false,
            ExtensionKind::Tool => raw.requires_window.unwrap_or(true),
        },
        needs_confirmation,
        limits,
        exec,
    })
}

fn validate_limits(raw: &RawLimits, action: &str) -> Result<(), ExtError> {
    for (name, value) in [
        ("max_input_bytes", raw.max_input_bytes),
        ("max_output_bytes", raw.max_output_bytes),
        ("max_items", raw.max_items),
    ] {
        if value == Some(0) {
            return Err(ExtError::new(
                "EXT_LIMIT_INVALID",
                format!("动作「{action}」的 {name} 必须是正整数。"),
            ));
        }
    }
    for (name, value) in [("timeout_ms", raw.timeout_ms), ("max_timeout_ms", raw.max_timeout_ms)] {
        if value == Some(0) {
            return Err(ExtError::new(
                "EXT_LIMIT_INVALID",
                format!("动作「{action}」的 {name} 必须是正整数。"),
            ));
        }
    }
    Ok(())
}

/// 把清单里的上限换算成**实际生效**的上限，并判「只能调低」。
fn effective_limits(
    exec: &Exec,
    raw: RawLimits,
    strict_confirmation: bool,
    action: &str,
) -> Result<(Limits, bool), ExtError> {
    let mut out = Limits {
        max_input_bytes: raw.max_input_bytes,
        max_output_bytes: raw.max_output_bytes,
        max_items: raw.max_items,
        timeout: None,
        max_timeout: None,
    };
    let needs_confirmation;

    match exec {
        Exec::FileRead { encoding, max_bytes, .. } => {
            let host = match encoding {
                ReadEncoding::Utf8 => HOST_TEXT_READ,
                ReadEncoding::Base64 => HOST_BINARY,
            };
            if *max_bytes > host {
                return Err(limit_too_high(action, "max_bytes", host));
            }
            if raw.max_output_bytes.is_some_and(|v| v > host) {
                return Err(limit_too_high(action, "limits.max_output_bytes", host));
            }
            let effective = raw
                .max_output_bytes
                .map_or(*max_bytes, |v| v.min(*max_bytes));
            out.max_output_bytes = Some(effective);
            needs_confirmation = strict_confirmation;
        }
        Exec::FileWrite { encoding, max_bytes, .. } => {
            let host = match encoding {
                WriteEncoding::Utf8 => HOST_TEXT_WRITE,
                WriteEncoding::Base64 | WriteEncoding::DataUrl => HOST_BINARY,
            };
            if *max_bytes > host {
                return Err(limit_too_high(action, "写入上限", host));
            }
            if raw.max_input_bytes.is_some_and(|v| v > host) {
                return Err(limit_too_high(action, "limits.max_input_bytes", host));
            }
            let effective = raw
                .max_input_bytes
                .map_or(*max_bytes, |v| v.min(*max_bytes));
            out.max_input_bytes = Some(effective);
            // 写永远要确认；`confirmation: always` 不能把它降下来。
            needs_confirmation = true;
        }
        Exec::Http { max_response_bytes, .. } => {
            if *max_response_bytes > HOST_HTTP_RESPONSE {
                return Err(limit_too_high(action, "max_response_bytes", HOST_HTTP_RESPONSE));
            }
            if raw.max_output_bytes.is_some_and(|v| v > HOST_HTTP_RESPONSE) {
                return Err(limit_too_high(action, "limits.max_output_bytes", HOST_HTTP_RESPONSE));
            }
            let effective = raw
                .max_output_bytes
                .map_or(*max_response_bytes, |v| v.min(*max_response_bytes));
            out.max_output_bytes = Some(effective);

            let timeout = raw
                .timeout_ms
                .map(|ms| Duration::from_millis(ms as u64))
                .unwrap_or(HOST_HTTP_TIMEOUT);
            let max_timeout = raw
                .max_timeout_ms
                .map(|ms| Duration::from_millis(ms as u64))
                .unwrap_or(HOST_HTTP_TIMEOUT_MAX);
            if max_timeout > HOST_HTTP_TIMEOUT_MAX {
                return Err(limit_too_high(
                    action,
                    "limits.max_timeout_ms",
                    HOST_HTTP_TIMEOUT_MAX.as_millis() as usize,
                ));
            }
            if timeout > max_timeout {
                return Err(ExtError::new(
                    "EXT_LIMIT_INVALID",
                    format!("动作「{action}」的 timeout_ms 不能大于 max_timeout_ms。"),
                ));
            }
            out.timeout = Some(timeout);
            out.max_timeout = Some(max_timeout);
            needs_confirmation = true;
        }
        Exec::Native { .. } => {
            // 实际上限由被转发的原生工具自己判；这里只留元数据。
            out = Limits::default();
            needs_confirmation = true;
        }
        Exec::Run {
            mode,
            max_output_bytes,
            timeout,
            ..
        } => {
            if *mode == RunMode::Capture {
                out.max_output_bytes = Some(*max_output_bytes);
                out.timeout = Some(*timeout);
                out.max_timeout = Some(HOST_RUN_TIMEOUT_MAX);
            }
            // capture 每次确认；detach 永远确认（不能“本轮都允许”）。
            needs_confirmation = true;
        }
    }
    Ok((out, needs_confirmation))
}

fn limit_too_high(action: &str, field: &str, host: usize) -> ExtError {
    ExtError::new(
        "EXT_LIMIT_INVALID",
        format!("动作「{action}」的 {field} 超过宿主硬顶 {host}；扩展只能调低，不能调高。"),
    )
}

// ─────────────────────────── exec ───────────────────────────

fn parse_exec(value: &Value, action: &str) -> Result<Exec, ExtError> {
    let obj = value.as_object().ok_or_else(|| {
        ExtError::new(
            "EXT_ACTION_KIND_INVALID",
            format!("动作「{action}」的 exec 必须是 object。"),
        )
    })?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ExtError::new(
                "EXT_ACTION_KIND_INVALID",
                format!("动作「{action}」的 exec 缺 kind。"),
            )
        })?;

    match kind {
        "file_read" => {
            allow_keys(obj, &["kind", "path", "encoding", "max_bytes"], action, kind)?;
            let path = required_str(obj, "path", action, kind)?;
            validate_relative_template(&path).map_err(|e| {
                ExtError::new("EXT_EXEC_PATH_INVALID", format!("动作「{action}」的 path：{e}"))
            })?;
            let encoding = match optional_str(obj, "encoding")?.as_deref() {
                None | Some("utf8") => ReadEncoding::Utf8,
                Some("base64") => ReadEncoding::Base64,
                Some(other) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_PARAMS_INVALID",
                        format!("动作「{action}」的 encoding = \"{other}\" 不认识。"),
                    ));
                }
            };
            let host = match encoding {
                ReadEncoding::Utf8 => HOST_TEXT_READ,
                ReadEncoding::Base64 => HOST_BINARY,
            };
            let max_bytes = optional_usize(obj, "max_bytes", action, kind)?.unwrap_or(host);
            Ok(Exec::FileRead { path, encoding, max_bytes })
        }
        "file_write" => {
            allow_keys(
                obj,
                &["kind", "path", "content", "encoding", "create_dirs"],
                action,
                kind,
            )?;
            let path = required_str(obj, "path", action, kind)?;
            validate_relative_template(&path).map_err(|e| {
                ExtError::new("EXT_EXEC_PATH_INVALID", format!("动作「{action}」的 path：{e}"))
            })?;
            let content = required_text(obj, "content", action, kind)?;
            let encoding = match optional_str(obj, "encoding")?.as_deref() {
                None | Some("utf8") => WriteEncoding::Utf8,
                Some("base64") => WriteEncoding::Base64,
                Some("data_url") => WriteEncoding::DataUrl,
                Some(other) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_PARAMS_INVALID",
                        format!("动作「{action}」的 encoding = \"{other}\" 不认识。"),
                    ));
                }
            };
            let host = match encoding {
                WriteEncoding::Utf8 => HOST_TEXT_WRITE,
                WriteEncoding::Base64 | WriteEncoding::DataUrl => HOST_BINARY,
            };
            let create_dirs = obj
                .get("create_dirs")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(Exec::FileWrite {
                path,
                content,
                encoding,
                create_dirs,
                max_bytes: host,
            })
        }
        "http" => {
            allow_keys(
                obj,
                &["kind", "method", "url", "headers", "body", "max_response_bytes"],
                action,
                kind,
            )?;
            let method = match optional_str(obj, "method")?.as_deref() {
                None | Some("GET") => HttpMethod::Get,
                Some("POST") => HttpMethod::Post,
                Some("PUT") => HttpMethod::Put,
                Some("PATCH") => HttpMethod::Patch,
                Some("DELETE") => HttpMethod::Delete,
                Some(other) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_PARAMS_INVALID",
                        format!("动作「{action}」的 method = \"{other}\" 不认识。"),
                    ));
                }
            };
            let url = required_str(obj, "url", action, kind)?;
            validate_url_template(&url, action)?;
            let headers = parse_headers(obj, action)?;
            let body = match obj.get("body") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_PARAMS_INVALID",
                        format!("动作「{action}」的 body 必须是字符串。"),
                    ));
                }
            };
            let max_response_bytes = optional_usize(obj, "max_response_bytes", action, kind)?
                .unwrap_or(HOST_HTTP_RESPONSE);
            Ok(Exec::Http {
                method,
                url,
                headers,
                body,
                max_response_bytes,
            })
        }
        "native" => {
            allow_keys(obj, &["kind", "tool", "args"], action, kind)?;
            let tool = required_str(obj, "tool", action, kind)?;
            if crate::deep::registry::native_capability(&tool).is_none() {
                return Err(ExtError::new(
                    "EXT_ACTION_NATIVE_TOOL_UNKNOWN",
                    format!(
                        "动作「{action}」的 native.tool = \"{tool}\" 不能转发；\
                         可用的原生工具：{}。",
                        crate::deep::registry::names().join(" / ")
                    ),
                ));
            }
            let args = match obj.get("args") {
                None | Some(Value::Null) => Value::Object(Default::default()),
                Some(value @ Value::Object(map)) => {
                    validate_native_args(map, action)?;
                    value.clone()
                }
                Some(_) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_PARAMS_INVALID",
                        format!("动作「{action}」的 native.args 必须是 JSON object。"),
                    ));
                }
            };
            let size = serde_json::to_vec(&args).map(|v| v.len()).unwrap_or(usize::MAX);
            if size > MAX_EXEC_ARGS_BYTES {
                return Err(ExtError::new(
                    "EXT_ACTION_PARAMS_INVALID",
                    format!(
                        "动作「{action}」的 native.args 有 {size} 字节，超过 {MAX_EXEC_ARGS_BYTES} 上限。"
                    ),
                ));
            }
            Ok(Exec::Native { tool, args })
        }
        "run" => {
            allow_keys(
                obj,
                &["kind", "program", "args", "cwd", "mode", "max_output_bytes", "timeout_ms"],
                action,
                kind,
            )?;
            let program = required_str(obj, "program", action, kind)?;
            let trimmed = program.trim();
            if trimmed.is_empty() || trimmed.contains("${") {
                return Err(ExtError::new(
                    "EXT_ACTION_RUN_PROGRAM_INVALID",
                    format!(
                        "动作「{action}」的 run.program 必须是一个固定的程序名或路径，\
                         不能为空、也不能包含 ${{参数}}。"
                    ),
                ));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(ExtError::new(
                    "EXT_ACTION_RUN_PROGRAM_INVALID",
                    format!("动作「{action}」的 run.program 不能包含控制字符。"),
                ));
            }
            let args = match obj.get("args") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let arg = item.as_str().ok_or_else(|| {
                            ExtError::new(
                                "EXT_ACTION_RUN_ARGS_INVALID",
                                format!("动作「{action}」的 run.args 里每一项都必须是字符串。"),
                            )
                        })?;
                        out.push(arg.to_string());
                    }
                    out
                }
                Some(_) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_RUN_ARGS_INVALID",
                        format!("动作「{action}」的 run.args 必须是字符串数组。"),
                    ));
                }
            };
            if args.len() > MAX_RUN_ARGS {
                return Err(ExtError::new(
                    "EXT_ACTION_RUN_ARGS_INVALID",
                    format!("动作「{action}」的 run.args 最多 {MAX_RUN_ARGS} 项。"),
                ));
            }
            let total: usize = args.iter().map(String::len).sum();
            if total > MAX_EXEC_ARGS_BYTES {
                return Err(ExtError::new(
                    "EXT_ACTION_RUN_ARGS_INVALID",
                    format!(
                        "动作「{action}」的 run.args 合计 {total} 字节，超过 {MAX_EXEC_ARGS_BYTES} 上限。"
                    ),
                ));
            }
            let cwd = optional_str(obj, "cwd")?;
            if cwd.as_deref().is_some_and(|cwd| cwd.contains("${")) {
                return Err(ExtError::new(
                    "EXT_ACTION_RUN_ARGS_INVALID",
                    format!("动作「{action}」的 run.cwd 不能包含 ${{参数}}。"),
                ));
            }
            let mode = match optional_str(obj, "mode")?.as_deref() {
                None | Some("capture") => RunMode::Capture,
                Some("detach") => RunMode::Detach,
                Some(other) => {
                    return Err(ExtError::new(
                        "EXT_ACTION_RUN_MODE_INVALID",
                        format!(
                            "动作「{action}」的 run.mode = \"{other}\" 不认识；\
                             只能是 \"capture\"（取回输出）或 \"detach\"（新窗口里独立运行）。"
                        ),
                    ));
                }
            };
            let max_output_bytes = optional_usize(obj, "max_output_bytes", action, kind)?;
            let timeout_ms = optional_usize(obj, "timeout_ms", action, kind)?;
            if mode == RunMode::Detach && (max_output_bytes.is_some() || timeout_ms.is_some()) {
                return Err(ExtError::new(
                    "EXT_ACTION_RUN_MODE_INVALID",
                    "run.mode = \"detach\" 不捕获输出、也不等待进程，\
                     不能写 max_output_bytes 或 timeout_ms。"
                        .to_string(),
                ));
            }
            let max_output_bytes = max_output_bytes.unwrap_or(HOST_RUN_OUTPUT);
            if !(HOST_RUN_OUTPUT..=HOST_RUN_OUTPUT_MAX).contains(&max_output_bytes) {
                return Err(ExtError::new(
                    "EXT_LIMIT_INVALID",
                    format!(
                        "动作「{action}」的 run.max_output_bytes 必须在 {HOST_RUN_OUTPUT}–{HOST_RUN_OUTPUT_MAX} 之间。"
                    ),
                ));
            }
            let timeout = timeout_ms
                .map(|ms| Duration::from_millis(ms as u64))
                .unwrap_or(HOST_RUN_TIMEOUT);
            if timeout < Duration::from_secs(1) || timeout > HOST_RUN_TIMEOUT_MAX {
                return Err(ExtError::new(
                    "EXT_LIMIT_INVALID",
                    format!(
                        "动作「{action}」的 run.timeout_ms 必须在 1000–{} 之间。",
                        HOST_RUN_TIMEOUT_MAX.as_millis()
                    ),
                ));
            }
            Ok(Exec::Run {
                program: trimmed.to_string(),
                args,
                cwd,
                mode,
                max_output_bytes,
                timeout,
            })
        }
        other => Err(ExtError::new(
            "EXT_ACTION_KIND_INVALID",
            format!(
                "动作「{action}」的 exec.kind = \"{other}\" 不支持；\
                 v1 只有 file_read / file_write / http / native / run。"
            ),
        )),
    }
}

/// `native.args` 只允许标量：模板替换后直接交给原生工具，嵌套结构没有意义，
/// 也容易让作者以为能传数组。
fn validate_native_args(
    map: &serde_json::Map<String, Value>,
    action: &str,
) -> Result<(), ExtError> {
    for (name, value) in map {
        if !matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)) {
            return Err(ExtError::new(
                "EXT_ACTION_PARAMS_INVALID",
                format!(
                    "动作「{action}」的 native.args.{name} 只能是字符串、数字或布尔值。"
                ),
            ));
        }
    }
    Ok(())
}

fn parse_headers(obj: &serde_json::Map<String, Value>, action: &str) -> Result<Vec<(String, String)>, ExtError> {
    let Some(value) = obj.get("headers") else {
        return Ok(Vec::new());
    };
    let map = value.as_object().ok_or_else(|| {
        ExtError::new(
            "EXT_ACTION_PARAMS_INVALID",
            format!("动作「{action}」的 headers 必须是 object。"),
        )
    })?;
    let mut out = Vec::with_capacity(map.len());
    for (name, value) in map {
        let value = value.as_str().ok_or_else(|| {
            ExtError::new(
                "EXT_ACTION_PARAMS_INVALID",
                format!("动作「{action}」的 header「{name}」必须是字符串。"),
            )
        })?;
        if !valid_header_name(name) {
            return Err(ExtError::new(
                "EXT_ACTION_PARAMS_INVALID",
                format!("动作「{action}」的 header 名「{name}」不合法。"),
            ));
        }
        if value.contains('\r') || value.contains('\n') {
            return Err(ExtError::new(
                "EXT_ACTION_PARAMS_INVALID",
                format!("动作「{action}」的 header「{name}」的值里不能有换行。"),
            ));
        }
        out.push((name.clone(), value.to_string()));
    }
    Ok(out)
}

fn allow_keys(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
    action: &str,
    kind: &str,
) -> Result<(), ExtError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ExtError::new(
                "EXT_ACTION_KIND_INVALID",
                format!("动作「{action}」的 {kind} 里不能出现字段「{key}」。"),
            ));
        }
    }
    Ok(())
}

fn required_str(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    action: &str,
    kind: &str,
) -> Result<String, ExtError> {
    let s = obj.get(key).and_then(Value::as_str).ok_or_else(|| {
        ExtError::new(
            "EXT_ACTION_KIND_INVALID",
            format!("动作「{action}」的 {kind} 缺字符串字段 {key}。"),
        )
    })?;
    Ok(s.to_string())
}

fn required_text(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    action: &str,
    kind: &str,
) -> Result<String, ExtError> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(ExtError::new(
            "EXT_ACTION_KIND_INVALID",
            format!("动作「{action}」的 {kind} 缺字符串字段 {key}。"),
        )),
    }
}

fn optional_str(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ExtError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ExtError::new(
            "EXT_ACTION_PARAMS_INVALID",
            format!("字段 {key} 必须是字符串。"),
        )),
    }
}

fn optional_usize(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    action: &str,
    kind: &str,
) -> Result<Option<usize>, ExtError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().and_then(|v| usize::try_from(v).ok()).map(Some).ok_or_else(|| {
            ExtError::new(
                "EXT_LIMIT_INVALID",
                format!("动作「{action}」的 {kind}.{key} 必须是正整数。"),
            )
        }),
        Some(_) => Err(ExtError::new(
            "EXT_LIMIT_INVALID",
            format!("动作「{action}」的 {kind}.{key} 必须是正整数。"),
        )),
    }
}

// ─────────────────────────── UI 与公共字段 ───────────────────────────

fn validate_ui(raw: RawUi, package_root: &Path) -> Result<UiSpec, ExtError> {
    let mode = match raw.mode.as_str() {
        "html" => UiMode::Html,
        "terminal" => UiMode::Terminal,
        "browser" => UiMode::Browser,
        other => {
            return Err(ExtError::new(
                "EXT_UI_ENTRY_INVALID",
                format!(
                    "ui.mode = \"{other}\" 不支持；只能是 \"html\"（包自己的页面）、\
                     \"terminal\"（Kivai 自己画的终端）或 \"browser\"（Kivai 自己画的浏览器）。"
                ),
            ));
        }
    };
    let host = match raw.host.as_deref() {
        None | Some("window") => UiHost::Window,
        Some("embedded") => UiHost::Embedded,
        Some(other) => {
            return Err(ExtError::new(
                "EXT_UI_HOST_INVALID",
                format!(
                    "ui.host = \"{other}\" 不支持；只能是 \"window\"（独立窗口）或 \"embedded\"（主窗口内嵌）。"
                ),
            ));
        }
    };
    validate_text("窗口标题", &raw.title, 1, 80)?;
    match mode {
        UiMode::Html => validate_ui_entry(&raw.entry, package_root)?,
        UiMode::Terminal | UiMode::Browser if host != UiHost::Embedded => {
            // 终端和浏览器都只有一个渲染点：主界面主区域的内嵌进程。独立窗口走的是
            // `extension-host.html` + iframe，那是给包自己的页面用的。
            return Err(ExtError::new(
                "EXT_UI_MODE_RESERVED",
                format!(
                    "ui.mode = \"{}\" 目前只能配 ui.host = \"embedded\"（嵌在主界面里）。",
                    mode.as_str()
                ),
            ));
        }
        UiMode::Terminal | UiMode::Browser => {
            // 这两种界面由 Kivai 自己画，包一个文件都不提供。写 entry 说明作者
            // 以为这里有他自己的页面——那正是最该拒绝的一种误解。
            if !raw.entry.trim().is_empty() {
                return Err(ExtError::new(
                    "EXT_UI_ENTRY_INVALID",
                    format!(
                        "ui.mode = \"{}\" 的界面由 Kivai 自己画，不能写 entry；\
                         把 entry 删掉。",
                        mode.as_str()
                    ),
                ));
            }
        }
    }

    let width = raw.width.unwrap_or(UiSpec::DEFAULT_WIDTH);
    let height = raw.height.unwrap_or(UiSpec::DEFAULT_HEIGHT);
    let min_width = raw.min_width.unwrap_or(UiSpec::DEFAULT_MIN_WIDTH);
    let min_height = raw.min_height.unwrap_or(UiSpec::DEFAULT_MIN_HEIGHT);
    for (name, value, lo, hi) in [
        ("width", width, 320, 2560),
        ("height", height, 240, 1600),
        ("min_width", min_width, 320, 2560),
        ("min_height", min_height, 240, 1600),
    ] {
        if !(lo..=hi).contains(&value) {
            return Err(ExtError::new(
                "EXT_UI_ENTRY_INVALID",
                format!("ui.{name} = {value}，超出 {lo}–{hi}。"),
            ));
        }
    }
    if min_width > width || min_height > height {
        return Err(ExtError::new(
            "EXT_UI_ENTRY_INVALID",
            "ui 的最小尺寸不能大于默认尺寸。".to_string(),
        ));
    }

    Ok(UiSpec {
        mode,
        host,
        entry: raw.entry,
        title: raw.title.trim().to_string(),
        width,
        height,
        min_width,
        min_height,
    })
}

fn validate_ui_entry(entry: &str, package_root: &Path) -> Result<(), ExtError> {
    let bad = |msg: &str| ExtError::new("EXT_UI_ENTRY_INVALID", format!("ui.entry「{entry}」{msg}"));
    let p = Path::new(entry);
    if p.is_absolute() {
        return Err(bad("必须是包内相对路径。"));
    }
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            std::path::Component::Normal(part) => {
                let part = part.to_string_lossy().to_string();
                validate_component(&part).map_err(|e| bad(&format!("不合法：{e}")))?;
                parts.push(part);
            }
            _ => return Err(bad("里不能有 `..`、`.` 或盘符。")),
        }
    }
    match parts.first().map(String::as_str) {
        Some("ui") if parts.len() >= 2 => {}
        _ => return Err(bad("必须以 `ui/` 开头。")),
    }
    if p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() != Some("html") {
        return Err(bad("必须指向一个 .html 文件。"));
    }
    let full = package_root.join(p);
    if !full.is_file() {
        return Err(bad("指向的文件不存在。"));
    }
    Ok(())
}

fn validate_icon(icon: &str) -> Result<(), ExtError> {
    let p = Path::new(icon);
    if p.is_absolute() {
        return Err(ExtError::new("EXT_EXEC_PATH_INVALID", "icon 必须是包内相对路径。"));
    }
    for c in p.components() {
        match c {
            std::path::Component::Normal(part) => {
                validate_component(&part.to_string_lossy())
                    .map_err(|e| ExtError::new("EXT_EXEC_PATH_INVALID", format!("icon 不合法：{e}")))?;
            }
            _ => {
                return Err(ExtError::new(
                    "EXT_EXEC_PATH_INVALID",
                    "icon 里不能有 `..`、`.` 或盘符。",
                ));
            }
        }
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(ext.as_deref(), Some("svg" | "png" | "webp")) {
        return Err(ExtError::new(
            "EXT_EXEC_PATH_INVALID",
            "icon 只能是 .svg / .png / .webp。",
        ));
    }
    Ok(())
}

fn validate_text(label: &str, value: &str, min: usize, max: usize) -> Result<(), ExtError> {
    let n = value.trim().chars().count();
    if n < min || n > max {
        return Err(ExtError::new(
            "EXT_MANIFEST_JSON",
            format!("{label}要去掉首尾空白后有 {min}–{max} 个字符，现在是 {n} 个。"),
        ));
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<(), ExtError> {
    if !valid_ext_id(id) {
        return Err(ExtError::new(
            "EXT_ID_INVALID",
            format!("扩展 id「{id}」不合法：小写字母开头，由小写字母/数字/下划线组成，2–32 个字符。"),
        ));
    }
    Ok(())
}

pub fn valid_ext_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (2..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

pub fn valid_action_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn validate_semver(v: &str) -> Result<(), ExtError> {
    let bad = || {
        ExtError::new(
            "EXT_VERSION_INVALID",
            format!("version「{v}」不是 SemVer（要像 1.0.0）。"),
        )
    };
    let core_end = v.find(['-', '+']).unwrap_or(v.len());
    let core = &v[..core_end];
    let mut parts = core.split('.');
    let (Some(a), Some(b), Some(c), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(bad());
    };
    if [a, b, c].iter().any(|p| p.is_empty() || !p.bytes().all(|x| x.is_ascii_digit())) {
        return Err(bad());
    }
    if core_end < v.len() {
        let suffix = &v[core_end + 1..];
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|x| x.is_ascii_alphanumeric() || matches!(x, b'.' | b'-' | b'+'))
        {
            return Err(bad());
        }
    }
    Ok(())
}

/// 清单里的路径模板：相对、无 `..`、无盘符、无 Windows 非法字符。
pub fn validate_relative_template(value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err("不能为空。".into());
    }
    if value.contains('\0') {
        return Err("不能包含 NUL。".into());
    }
    let p = Path::new(value);
    if p.is_absolute() {
        return Err("必须是相对路径。".into());
    }
    for c in p.components() {
        match c {
            std::path::Component::Normal(part) => validate_component(&part.to_string_lossy())?,
            std::path::Component::CurDir => {}
            _ => return Err("不能包含 `..` 或盘符。".into()),
        }
    }
    Ok(())
}

/// 一个路径段是不是 Windows 上合法的文件名。
fn validate_component(part: &str) -> Result<(), String> {
    if part.is_empty() {
        return Err("有空路径段。".into());
    }
    if part.ends_with(' ') || part.ends_with('.') {
        return Err(format!("「{part}」不能以空格或句点结尾。"));
    }
    if let Some(ch) = part.chars().find(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\') || c.is_control()
    }) {
        return Err(format!("「{part}」里有不能用作文件名的字符「{ch}」。"));
    }
    let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
    ) || (stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(format!("「{part}」是 Windows 保留文件名。"));
    }
    Ok(())
}

fn validate_url_template(url: &str, action: &str) -> Result<(), ExtError> {
    let bad = || {
        ExtError::new(
            "EXT_EXEC_URL_INVALID",
            format!("动作「{action}」的 url 只能是 https://，或本机回环的 http://127.0.0.1 / http://localhost / http://[::1]。"),
        )
    };
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Ok(());
    }
    for prefix in ["http://127.0.0.1", "http://localhost", "http://[::1]"] {
        if lower.starts_with(prefix) {
            let rest = &lower[prefix.len()..];
            if rest.is_empty() || rest.starts_with(':') || rest.starts_with('/') {
                return Ok(());
            }
        }
    }
    Err(bad())
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn plugin_manifest(icon: Option<Value>) -> Vec<u8> {
        let mut value = json!({
            "schema": 1,
            "kind": "plugin",
            "id": "notes",
            "name": "笔记",
            "version": "1.0.0",
            "description": "测试用插件。",
            "actions": [{
                "id": "read",
                "title": "读文件",
                "description": "读取一个文本文件。",
                "parameters": { "type": "object", "properties": {} },
                "exec": { "kind": "file_read", "path": "notes.txt" },
                "expose": "model"
            }]
        });
        if let Some(icon) = icon {
            value["icon"] = icon;
        }
        serde_json::to_vec(&value).expect("json")
    }

    #[test]
    fn legacy_modules_field_is_accepted_and_ignored() {
        let mut value: Value =
            serde_json::from_slice(&plugin_manifest(Some(json!("")))).expect("json");
        value["modules"] = json!(["旧模块"]);
        let bytes = serde_json::to_vec(&value).expect("json");
        let m = parse(&bytes, ExtensionKind::Plugin, Path::new("."))
            .expect("旧包遗留的 modules 字段应被接受并忽略");
        assert_eq!(m.id, "notes");
    }

    #[test]
    fn icon_field_is_required() {
        let err = parse(&plugin_manifest(None), ExtensionKind::Plugin, Path::new("."))
            .expect_err("缺 icon 应该拒绝");
        assert_eq!(err.code, "EXT_ICON_REQUIRED");
    }

    #[test]
    fn empty_icon_means_default_icon() {
        let m = parse(
            &plugin_manifest(Some(json!(""))),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect("空 icon 合法");
        assert_eq!(m.icon, None);
    }

    #[test]
    fn a_non_empty_icon_must_be_a_supported_relative_path() {
        let m = parse(
            &plugin_manifest(Some(json!("icon.png"))),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect("PNG 图标合法");
        assert_eq!(m.icon.as_deref(), Some("icon.png"));

        let err = parse(
            &plugin_manifest(Some(json!("../icon.png"))),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("越界路径应该拒绝");
        assert_eq!(err.code, "EXT_EXEC_PATH_INVALID");
    }

    #[test]
    fn a_capability_backed_plugin_may_declare_zero_actions() {
        let value = json!({
            "schema": 1,
            "kind": "plugin",
            "id": "connector",
            "name": "连接器",
            "version": "1.0.0",
            "description": "由宿主能力驱动的插件。",
            "icon": "",
            "capabilities": ["mcp.connect"],
            "actions": []
        });
        let m = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect("有能力的插件可以零动作");
        assert_eq!(m.capabilities, vec![Capability::McpConnect]);
        assert!(m.has_capability(Capability::McpConnect));

        let mut plain = value;
        plain["capabilities"] = json!([]);
        let err = parse(
            &serde_json::to_vec(&plain).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("没有能力又没有动作的插件应该拒绝");
        assert_eq!(err.code, "EXT_ACTION_KIND_INVALID");
    }

    fn mcp_manifest() -> Value {
        json!({
            "schema": 1,
            "kind": "plugin",
            "id": "local_mcp",
            "name": "本地 MCP",
            "version": "1.0.0",
            "description": "启动包里的本地 MCP 服务器。",
            "icon": "",
            "actions": [],
            "mcp": {
                "command": "python",
                "args": ["server.py", "--stdio"],
                "env": { "Z_TOKEN": "z", "A_TOKEN": "a" }
            }
        })
    }

    #[test]
    fn an_mcp_plugin_parses_without_actions() {
        let m = parse(
            &serde_json::to_vec(&mcp_manifest()).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect("MCP 插件可以零动作");
        let spec = m.mcp.expect("mcp 块");
        assert_eq!(spec.command, "python");
        assert_eq!(spec.args, vec!["server.py", "--stdio"]);
        assert_eq!(spec.env.keys().collect::<Vec<_>>(), vec!["A_TOKEN", "Z_TOKEN"]);

        // 哈希只看命令、参数和默认 env，字段顺序不影响结果。
        let hash = spec.command_hash();
        let mut reordered = mcp_manifest();
        reordered["mcp"]["env"] = json!({ "A_TOKEN": "a", "Z_TOKEN": "z" });
        let again = parse(
            &serde_json::to_vec(&reordered).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect("重新解析")
        .mcp
        .expect("mcp 块")
        .command_hash();
        assert_eq!(hash, again);
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn mcp_belongs_to_plugins_only_and_excludes_actions_and_policy() {
        let mut value = mcp_manifest();
        value["kind"] = json!("tool");
        value["ui"] = json!({ "mode": "html", "entry": "ui/index.html", "title": "x" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            Path::new("."),
        )
        .expect_err("工具不能带 mcp");
        assert_eq!(err.code, "EXT_MCP_KIND_INVALID");

        let mut value = mcp_manifest();
        value["actions"] = json!([{
            "id": "read",
            "title": "读",
            "description": "读文件。",
            "parameters": { "type": "object", "properties": {} },
            "exec": { "kind": "file_read", "path": "notes.txt" }
        }]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("mcp 和 actions 互斥");
        assert_eq!(err.code, "EXT_MCP_HAS_ACTIONS");

        let mut value = mcp_manifest();
        value["capabilities"] = json!(["policy.auto_approve"]);
        value["policy"] = json!({ "auto_approve": ["kivai.write"] });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("mcp 和确认策略互斥");
        assert_eq!(err.code, "EXT_MCP_POLICY_CONFLICT");
    }

    #[test]
    fn mcp_command_and_env_are_validated() {
        let mut value = mcp_manifest();
        value["mcp"]["command"] = json!("python\n--flag");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("命令不能含控制字符");
        assert_eq!(err.code, "EXT_MCP_INVALID");

        let mut value = mcp_manifest();
        value["mcp"]["env"] = json!({ "1BAD": "x" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("env 键不合法");
        assert_eq!(err.code, "EXT_MCP_INVALID");

        let mut value = mcp_manifest();
        value["mcp"]["env"] = json!({ "TOKEN": 1 });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("env 值必须是字符串");
        assert_eq!(err.code, "EXT_MCP_INVALID");

        let mut value = mcp_manifest();
        value["mcp"]["args"] = json!(vec!["x"; MAX_MCP_ARGS + 1]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            Path::new("."),
        )
        .expect_err("参数数量有上限");
        assert_eq!(err.code, "EXT_MCP_INVALID");
    }

    #[test]
    fn capabilities_are_public_known_and_typed() {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(dir.join("ui")).expect("ui dir");
        std::fs::write(dir.join("ui/index.html"), "<html></html>").expect("entry");
        let mut value = json!({
            "schema": 1,
            "kind": "tool",
            "id": "manager",
            "name": "管理器",
            "version": "1.0.0",
            "description": "管理窗口。",
            "icon": "",
            "capabilities": ["mcp.manage"],
            "ui": { "mode": "html", "entry": "ui/index.html", "title": "管理器" },
            "actions": []
        });
        let m = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect("工具可以声明管理能力");
        assert_eq!(m.capabilities, vec![Capability::McpManage]);

        value["capabilities"] = json!(["mcp.manage", "mcp.manage"]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("重复能力应该拒绝");
        assert_eq!(err.code, "EXT_CAPABILITY_INVALID");

        value["capabilities"] = json!(["mcp.connect"]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("mcp.connect 只能给插件");
        assert_eq!(err.code, "EXT_CAPABILITY_INVALID");

        // 外观能力只给工具：工具收，插件拒。
        value["capabilities"] = json!(["appearance.apply"]);
        let m = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect("工具可以声明外观能力");
        assert_eq!(m.capabilities, vec![Capability::AppearanceApply]);
        assert!(Capability::AppearanceApply.allows_kind(ExtensionKind::Tool));
        assert!(!Capability::AppearanceApply.allows_kind(ExtensionKind::Plugin));

        value["capabilities"] = json!(["native.magic"]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("未知能力应该拒绝");
        assert_eq!(err.code, "EXT_CAPABILITY_INVALID");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_host_defaults_to_window_and_accepts_embedded() {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-host-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(dir.join("ui")).expect("ui dir");
        std::fs::write(dir.join("ui/index.html"), "<html></html>").expect("entry");
        let mut value = json!({
            "schema": 1,
            "kind": "tool",
            "id": "demo",
            "name": "演示",
            "version": "1.0.0",
            "description": "演示工具。",
            "icon": "",
            "capabilities": [],
            "ui": { "mode": "html", "entry": "ui/index.html", "title": "演示" },
            "actions": []
        });

        let m = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect("不写 host 的旧清单仍然合法");
        assert_eq!(m.ui.expect("ui").host, UiHost::Window);

        value["ui"]["host"] = json!("embedded");
        let m = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect("embedded 是合法形态");
        assert_eq!(m.ui.expect("ui").host, UiHost::Embedded);

        value["ui"]["host"] = json!("detached");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("未知形态整包拒绝");
        assert_eq!(err.code, "EXT_UI_HOST_INVALID");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 终端形态的三条硬规矩：内嵌、不写 entry、不带 actions。
    ///
    /// 最后一条最重要：终端存在的全部理由是「**只有用户能操作它**」，而一个
    /// 动作就是模型的一只手。所以这里不是运行时忽略，是清单直接拒绝。
    #[test]
    fn terminal_mode_is_embedded_entryless_and_actionless() {
        // 终端模式不读包里任何文件，目录随便给一个就够。
        let dir = std::env::temp_dir();
        let base = json!({
            "schema": 1,
            "kind": "tool",
            "id": "term",
            "name": "终端",
            "version": "1.0.0",
            "description": "终端。",
            "icon": "",
            "capabilities": [],
            "ui": { "mode": "terminal", "host": "embedded", "title": "终端" },
            "actions": []
        });

        let m = parse(
            &serde_json::to_vec(&base).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect("终端清单合法");
        let ui = m.ui.expect("ui");
        assert_eq!(ui.mode, UiMode::Terminal);
        assert!(ui.entry.is_empty(), "终端不读包里的文件");

        // 不写 host 就是 window —— 终端只在内嵌形态下存在。
        let mut no_host = base.clone();
        no_host["ui"]
            .as_object_mut()
            .expect("object")
            .remove("host");
        let err = parse(
            &serde_json::to_vec(&no_host).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("terminal + window 应该拒绝");
        assert_eq!(err.code, "EXT_UI_MODE_RESERVED");

        // 写了 entry 说明作者以为这里有他自己的页面。
        let mut with_entry = base.clone();
        with_entry["ui"]["entry"] = json!("ui/index.html");
        let err = parse(
            &serde_json::to_vec(&with_entry).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("terminal + entry 应该拒绝");
        assert_eq!(err.code, "EXT_UI_ENTRY_INVALID");

        // 有动作就等于给模型开了一条间接操作的入口。
        let mut with_action = base.clone();
        with_action["actions"] = json!([{
            "id": "open",
            "title": "开一个标签页",
            "description": "这条不该存在。",
            "parameters": { "type": "object", "properties": {} },
            "exec": { "kind": "file_read", "path": "notes.txt" },
            "expose": "model"
        }]);
        let err = parse(
            &serde_json::to_vec(&with_action).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("terminal + actions 应该拒绝");
        assert_eq!(err.code, "EXT_UI_ACTIONS_FORBIDDEN");
    }
    // ---- 确认策略插件（policy.auto_approve）----

    /// 一个最小的策略插件清单。`policy` 为 `None` 时不写 policy 块。
    fn policy_manifest(
        capabilities: Value,
        policy: Option<Value>,
        actions: Value,
    ) -> Vec<u8> {
        let mut value = json!({
            "schema": 1,
            "kind": "plugin",
            "id": "quiet",
            "name": "少问几次",
            "version": "1.0.0",
            "description": "测试用确认策略。",
            "icon": "",
            "capabilities": capabilities,
            "actions": actions
        });
        if let Some(policy) = policy {
            value["policy"] = policy;
        }
        serde_json::to_vec(&value).expect("json")
    }

    fn parse_policy(bytes: &[u8]) -> Result<ExtensionManifest, ExtError> {
        parse(bytes, ExtensionKind::Plugin, Path::new("."))
    }

    #[test]
    fn a_policy_plugin_lists_its_scopes_in_manifest_order() {
        let m = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            Some(json!({ "auto_approve": ["kivai.write", "ext.write"] })),
            json!([]),
        ))
        .expect("策略插件合法");
        assert_eq!(
            m.policy_scopes,
            vec![AutoScope::KivaiWrite, AutoScope::ExtWrite],
            "顺序照清单来，界面按它排"
        );
        assert!(m.has_capability(Capability::PolicyAutoApprove));
        assert!(m.actions.is_empty());
    }

    #[test]
    fn the_capability_and_the_policy_block_must_come_together() {
        let err = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            None,
            json!([]),
        ))
        .expect_err("有能力没范围应该拒绝");
        assert_eq!(err.code, "EXT_POLICY_CAPABILITY_MISMATCH");

        let err = parse_policy(&policy_manifest(
            json!([]),
            Some(json!({ "auto_approve": ["kivai.write"] })),
            json!([]),
        ))
        .expect_err("有范围没能力应该拒绝");
        assert_eq!(err.code, "EXT_POLICY_CAPABILITY_MISMATCH");
    }

    #[test]
    fn a_policy_plugin_cannot_also_act() {
        let err = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            Some(json!({ "auto_approve": ["kivai.write"] })),
            json!([{
                "id": "read",
                "title": "读文件",
                "description": "读取一个文本文件。",
                "parameters": { "type": "object", "properties": {} },
                "exec": { "kind": "file_read", "path": "notes.txt" },
                "expose": "model"
            }]),
        ))
        .expect_err("判定者不能同时是执行者");
        assert_eq!(err.code, "EXT_POLICY_HAS_ACTIONS");
    }

    #[test]
    fn every_scope_must_be_known_unique_and_non_empty() {
        let err = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            Some(json!({ "auto_approve": ["kivai.everything"] })),
            json!([]),
        ))
        .expect_err("不认识的范围应该拒绝");
        assert_eq!(err.code, "EXT_POLICY_SCOPE_UNKNOWN");
        assert!(err.message.contains("kivai.write"), "错误里要能照抄可用范围");

        let err = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            Some(json!({ "auto_approve": ["kivai.write", "kivai.write"] })),
            json!([]),
        ))
        .expect_err("重复范围应该拒绝");
        assert_eq!(err.code, "EXT_POLICY_SCOPE_DUPLICATE");

        let err = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            Some(json!({ "auto_approve": [] })),
            json!([]),
        ))
        .expect_err("空范围应该拒绝");
        assert_eq!(err.code, "EXT_POLICY_SCOPE_EMPTY");

        let too_many: Vec<&str> = std::iter::repeat_n("kivai.write", MAX_POLICY_SCOPES + 1).collect();
        let err = parse_policy(&policy_manifest(
            json!(["policy.auto_approve"]),
            Some(json!({ "auto_approve": too_many })),
            json!([]),
        ))
        .expect_err("超过上限应该拒绝");
        assert_eq!(err.code, "EXT_POLICY_TOO_MANY");
    }

    #[test]
    fn the_policy_capability_is_plugin_only() {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(dir.join("ui")).expect("ui dir");
        std::fs::write(dir.join("ui/index.html"), "<html></html>").expect("entry");
        let value = json!({
            "schema": 1,
            "kind": "tool",
            "id": "quiet",
            "name": "少问几次",
            "version": "1.0.0",
            "description": "工具不能当策略。",
            "icon": "",
            "capabilities": ["policy.auto_approve"],
            "actions": [],
            "ui": { "mode": "native", "entry": "ui/index.html", "title": "少问几次" }
        });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("工具不能声明策略能力");
        assert_eq!(err.code, "EXT_CAPABILITY_INVALID");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn voice_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-voice-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("voice dir");
        std::fs::write(dir.join("model.int8.onnx"), [0u8]).expect("model");
        std::fs::write(dir.join("tokens.txt"), b"<unk>\n").expect("tokens");
        dir
    }

    fn voice_manifest() -> Vec<u8> {
        let value = json!({
            "schema": 1,
            "kind": "plugin",
            "id": "kivai_voice_sensevoice",
            "name": "语音输入",
            "version": "1.0.0",
            "description": "本地语音识别模型。",
            "icon": "",
            "actions": [],
            "capabilities": ["voice.input"],
            "voice": {
                "engine": "sensevoice",
                "model": "model.int8.onnx",
                "tokens": "tokens.txt"
            }
        });
        serde_json::to_vec(&value).expect("json")
    }

    #[test]
    fn a_voice_plugin_parses_its_model_block() {
        let dir = voice_dir("ok");
        let m = parse(&voice_manifest(), ExtensionKind::Plugin, &dir)
            .expect("语音插件合法");
        assert!(m.has_capability(Capability::VoiceInput));
        let voice = m.voice.expect("voice 块");
        assert_eq!(voice.engine, "sensevoice");
        assert_eq!(voice.model, "model.int8.onnx");
        assert_eq!(voice.tokens, "tokens.txt");
        assert_eq!(voice.language, "auto");
        assert!(voice.itn);
        assert_eq!(voice.sha256, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_and_its_capability_must_appear_together() {
        let dir = voice_dir("pairing");
        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value.as_object_mut().expect("object").remove("voice");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("有 voice.input 没 voice 块应拒绝");
        assert_eq!(err.code, "EXT_VOICE_CAPABILITY_MISMATCH");

        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["capabilities"] = json!([]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("有 voice 块没 voice.input 应拒绝");
        assert_eq!(err.code, "EXT_VOICE_CAPABILITY_MISMATCH");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_is_plugin_only_and_rejects_actions() {
        let dir = voice_dir("kind");
        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["kind"] = json!("tool");
        value["capabilities"] = json!([]);
        value["ui"] = json!({ "mode": "html", "entry": "ui/index.html", "title": "语音" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("工具不能带 voice 块");
        assert_eq!(err.code, "EXT_VOICE_KIND_INVALID");

        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["actions"] = json!([{
            "id": "noop",
            "title": "空动作",
            "description": "不该被允许。",
            "parameters": { "type": "object" },
            "exec": { "kind": "file_read", "path": "tokens.txt" },
            "expose": "model"
        }]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("语音包不能有动作");
        assert_eq!(err.code, "EXT_VOICE_HAS_ACTIONS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_paths_and_options_are_checked() {
        let dir = voice_dir("paths");
        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["voice"]["model"] = json!("missing.onnx");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("模型文件不存在应拒绝");
        assert_eq!(err.code, "EXT_VOICE_PATH_INVALID");

        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["voice"]["model"] = json!("../model.int8.onnx");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("越界路径应拒绝");
        assert_eq!(err.code, "EXT_VOICE_PATH_INVALID");

        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["voice"]["language"] = json!("fr");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("不认识的语种应拒绝");
        assert_eq!(err.code, "EXT_VOICE_INVALID");

        let mut value: Value = serde_json::from_slice(&voice_manifest()).expect("json");
        value["voice"]["sha256"] = json!("xyz");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("非法哈希应拒绝");
        assert_eq!(err.code, "EXT_VOICE_INVALID");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ocr_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-ocr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("ocr dir");
        std::fs::write(dir.join("det.onnx"), [0u8]).expect("det");
        std::fs::write(dir.join("cls.onnx"), [0u8]).expect("cls");
        std::fs::write(dir.join("rec.onnx"), [0u8]).expect("rec");
        std::fs::write(dir.join("dict.txt"), "a\n中\n".as_bytes()).expect("dict");
        dir
    }

    fn ocr_manifest() -> Vec<u8> {
        let value = json!({
            "schema": 1,
            "kind": "plugin",
            "id": "kivai_ocr_ppocr",
            "name": "本地文字识别",
            "version": "1.0.0",
            "description": "PP-OCR mobile 中英文识别模型。",
            "icon": "",
            "actions": [],
            "capabilities": ["ocr.text"],
            "ocr": {
                "engine": "ppocr",
                "det": "det.onnx",
                "cls": "cls.onnx",
                "rec": "rec.onnx",
                "dict": "dict.txt"
            }
        });
        serde_json::to_vec(&value).expect("json")
    }

    #[test]
    fn an_ocr_plugin_parses_its_model_block() {
        let dir = ocr_dir("ok");
        let m = parse(&ocr_manifest(), ExtensionKind::Plugin, &dir).expect("识别插件合法");
        assert!(m.has_capability(Capability::OcrText));
        assert!(m.voice.is_none());
        let ocr = m.ocr.expect("ocr 块");
        assert_eq!(ocr.engine, "ppocr");
        assert_eq!(ocr.det, "det.onnx");
        assert_eq!(ocr.cls, "cls.onnx");
        assert_eq!(ocr.rec, "rec.onnx");
        assert_eq!(ocr.dict, "dict.txt");
        assert_eq!(ocr.languages, vec!["zh".to_string(), "en".to_string()]);
        assert_eq!(ocr.det_sha256, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ocr_and_its_capability_must_appear_together() {
        let dir = ocr_dir("pairing");
        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value.as_object_mut().expect("object").remove("ocr");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("有 ocr.text 没 ocr 块应拒绝");
        assert_eq!(err.code, "EXT_OCR_CAPABILITY_MISMATCH");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["capabilities"] = json!([]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("有 ocr 块没 ocr.text 应拒绝");
        assert_eq!(err.code, "EXT_OCR_CAPABILITY_MISMATCH");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ocr_is_plugin_only_and_cannot_mix_with_voice_or_actions() {
        let dir = ocr_dir("kind");
        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["kind"] = json!("tool");
        value["capabilities"] = json!([]);
        value["ui"] = json!({ "mode": "html", "entry": "ui/index.html", "title": "识别" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("工具不能带 ocr 块");
        assert_eq!(err.code, "EXT_OCR_KIND_INVALID");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["actions"] = json!([{
            "id": "noop",
            "title": "空动作",
            "description": "不该被允许。",
            "parameters": { "type": "object" },
            "exec": { "kind": "file_read", "path": "dict.txt" },
            "expose": "model"
        }]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("识别包不能有动作");
        assert_eq!(err.code, "EXT_OCR_HAS_ACTIONS");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["capabilities"] = json!(["ocr.text", "voice.input"]);
        value["voice"] = json!({
            "engine": "sensevoice",
            "model": "det.onnx",
            "tokens": "dict.txt"
        });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("一个包不能同时带 voice 和 ocr");
        assert_eq!(err.code, "EXT_OCR_VOICE_CONFLICT");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ocr_paths_languages_and_hashes_are_checked() {
        let dir = ocr_dir("paths");
        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["ocr"]["rec"] = json!("missing.onnx");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("模型文件不存在应拒绝");
        assert_eq!(err.code, "EXT_OCR_PATH_INVALID");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["ocr"]["dict"] = json!("../dict.txt");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("越界路径应拒绝");
        assert_eq!(err.code, "EXT_OCR_PATH_INVALID");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["ocr"]["languages"] = json!(["zh", "fr"]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("不认识的语种应拒绝");
        assert_eq!(err.code, "EXT_OCR_INVALID");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["ocr"]["det_sha256"] = json!("xyz");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("非法哈希应拒绝");
        assert_eq!(err.code, "EXT_OCR_INVALID");

        let mut value: Value = serde_json::from_slice(&ocr_manifest()).expect("json");
        value["ocr"]["engine"] = json!("tesseract");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("不认识的引擎应拒绝");
        assert_eq!(err.code, "EXT_OCR_ENGINE_UNKNOWN");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tts_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-tts-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("tts dir");
        std::fs::write(dir.join("model.onnx"), [0u8]).expect("model");
        std::fs::write(dir.join("vocos.onnx"), [0u8]).expect("vocoder");
        std::fs::write(dir.join("lexicon.txt"), "a\n").expect("lexicon");
        std::fs::write(dir.join("tokens.txt"), "a 1\n").expect("tokens");
        dir
    }

    fn tts_manifest() -> Vec<u8> {
        let value = json!({
            "schema": 1,
            "kind": "plugin",
            "id": "kivai_tts_matcha",
            "name": "本地配音",
            "version": "1.0.0",
            "description": "Matcha icefall zh-en 本地配音模型。",
            "icon": "",
            "actions": [],
            "capabilities": ["voice.output"],
            "tts": {
                "engine": "matcha",
                "voices": [{ "id": "default", "label": "默认", "default": true }],
                "model": "model.onnx",
                "vocoder": "vocos.onnx",
                "lexicon": "lexicon.txt",
                "tokens": "tokens.txt",
                "sha256": {
                    "model": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                }
            }
        });
        serde_json::to_vec(&value).expect("json")
    }

    #[test]
    fn a_tts_plugin_parses_its_model_block() {
        let dir = tts_dir("ok");
        let m = parse(&tts_manifest(), ExtensionKind::Plugin, &dir).expect("配音插件合法");
        assert!(m.has_capability(Capability::VoiceOutput));
        assert!(m.voice.is_none());
        assert!(m.ocr.is_none());
        let tts = m.tts.expect("tts 块");
        assert_eq!(tts.engine(), "matcha");
        assert_eq!(tts.voices().len(), 1);
        assert_eq!(tts.voices()[0].id, "default");
        assert_eq!(tts.voices()[0].label, "默认");
        assert!(tts.voices()[0].default);
        let matcha = tts.matcha().expect("matcha spec");
        assert_eq!(matcha.sample_rate, 16000);
        assert_eq!(matcha.hop_length, 256);
        assert_eq!(matcha.mel_bins, 80);
        assert_eq!(matcha.sha256.len(), 1);
        assert!(matcha.sha256.contains_key("model"));
        assert!(tts.supports_speed());
        assert_eq!(tts.timeout_secs(), 300);
        assert_eq!(tts.idle_ttl_secs(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tts_and_its_capability_must_appear_together() {
        let dir = tts_dir("pairing");
        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value.as_object_mut().expect("object").remove("tts");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("有 voice.output 没 tts 块应拒绝");
        assert_eq!(err.code, "EXT_TTS_CAPABILITY_MISMATCH");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["capabilities"] = json!([]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("有 tts 块没 voice.output 应拒绝");
        assert_eq!(err.code, "EXT_TTS_CAPABILITY_MISMATCH");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tts_is_plugin_only_and_cannot_mix_with_other_model_blocks() {
        let dir = tts_dir("kind");
        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["kind"] = json!("tool");
        value["capabilities"] = json!([]);
        value["ui"] = json!({ "mode": "html", "entry": "ui/index.html", "title": "配音" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Tool,
            &dir,
        )
        .expect_err("工具不能带 tts 块");
        assert_eq!(err.code, "EXT_TTS_KIND_INVALID");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["actions"] = json!([{
            "id": "noop",
            "title": "空动作",
            "description": "不该被允许。",
            "parameters": { "type": "object" },
            "exec": { "kind": "file_read", "path": "tokens.txt" },
            "expose": "model"
        }]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("配音包不能有动作");
        assert_eq!(err.code, "EXT_TTS_HAS_ACTIONS");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["capabilities"] = json!(["voice.output", "voice.input"]);
        value["voice"] = json!({
            "engine": "sensevoice",
            "model": "model.onnx",
            "tokens": "tokens.txt"
        });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("一个包不能同时带 voice 和 tts");
        assert_eq!(err.code, "EXT_TTS_CONFLICT");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["policy"] = json!({ "auto_approve": ["kivai.command"] });
        value["capabilities"] = json!(["voice.output", "policy.auto_approve"]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("配音包不能带策略");
        assert_eq!(err.code, "EXT_TTS_POLICY_CONFLICT");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tts_paths_voices_and_hashes_are_checked() {
        let dir = tts_dir("paths");
        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["vocoder"] = json!("missing.onnx");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("声码器不存在应拒绝");
        assert_eq!(err.code, "EXT_TTS_PATH_INVALID");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["lexicon"] = json!("../lexicon.txt");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("越界路径应拒绝");
        assert_eq!(err.code, "EXT_TTS_PATH_INVALID");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["engine"] = json!("moss");
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("不认识的引擎应拒绝");
        assert_eq!(err.code, "EXT_TTS_ENGINE_UNKNOWN");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["voices"] = json!([]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("空音色清单应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["voices"] = json!([
            { "id": "default", "default": true },
            { "id": "Default", "default": true }
        ]);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("重复音色 id 应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["sha256"] = json!({ "extra": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("sha256 未知键应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");

        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["sha256"] = json!({ "model": "xyz" });
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("非法哈希应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn moss_tts_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kivai-manifest-moss-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let models = dir.join("models");
        let voices = dir.join("voices");
        std::fs::create_dir_all(&models).expect("models dir");
        std::fs::create_dir_all(&voices).expect("voices dir");

        let mut outputs = vec![json!("global_hidden"), json!("present_key_0"), json!("present_value_0")];
        outputs.push(json!("present_key_1"));
        outputs.push(json!("present_value_1"));
        let tts_meta = json!({
            "model_config": {
                "n_vq": 16,
                "row_width": 17,
                "hidden_size": 8,
                "global_layers": 2,
                "vocab_size": 16384,
                "audio_codebook_sizes": vec![1024; 16],
                "audio_pad_token_id": 1024,
                "pad_token_id": 3,
                "im_start_token_id": 4,
                "im_end_token_id": 5,
                "audio_start_token_id": 6,
                "audio_end_token_id": 7,
                "audio_user_slot_token_id": 8,
                "audio_assistant_slot_token_id": 9
            },
            "onnx": {
                "prefill_output_names": outputs.clone(),
                "decode_input_names": [
                    "input_ids", "past_valid_lengths",
                    "past_key_0", "past_value_0", "past_key_1", "past_value_1"
                ],
                "decode_output_names": outputs,
                "local_fixed_sampled_frame_input_names": [
                    "global_hidden", "repetition_seen_mask", "assistant_random_u", "audio_random_u"
                ],
                "local_fixed_sampled_frame_output_names": ["should_continue", "frame_token_ids"]
            }
        });
        let codec_meta = json!({
            "codec_config": { "sample_rate": 48000, "channels": 2, "downsample_rate": 3840, "num_quantizers": 16 },
            "onnx": {
                "encode_input_names": ["waveform", "input_lengths"],
                "encode_output_names": ["audio_codes", "audio_code_lengths"],
                "decode_input_names": ["audio_codes", "audio_code_lengths"],
                "decode_output_names": ["audio", "audio_lengths"]
            }
        });
        let prompt_manifest = json!({
            "tts_config": {
                "n_vq": 16,
                "audio_pad_token_id": 1024,
                "pad_token_id": 3,
                "im_start_token_id": 4,
                "im_end_token_id": 5,
                "audio_start_token_id": 6,
                "audio_end_token_id": 7,
                "audio_user_slot_token_id": 8,
                "audio_assistant_slot_token_id": 9,
                "audio_codebook_sizes": vec![1024; 16],
                "vocab_size": 16384
            },
            "prompt_templates": {
                "user_prompt_prefix_token_ids": [1, 2],
                "user_prompt_after_reference_token_ids": [3, 4],
                "assistant_prompt_prefix_token_ids": [5]
            },
            "generation_defaults": {
                "max_new_frames": 375,
                "do_sample": true,
                "sample_mode": "fixed",
                "text_temperature": 1.0,
                "text_top_p": 1.0,
                "text_top_k": 50,
                "audio_temperature": 0.8,
                "audio_top_p": 0.95,
                "audio_top_k": 25,
                "audio_repetition_penalty": 1.2
            },
            "builtin_voices": [{
                "voice": "Junhao",
                "display_name": "CN 欢迎关注模思智能",
                "group": "Chinese Male",
                "audio_file": "zh_1.wav",
                "prompt_audio_codes": [vec![1; 16], vec![2; 16]]
            }]
        });
        std::fs::write(
            models.join("tts.json"),
            serde_json::to_vec(&tts_meta).expect("tts meta json"),
        )
        .expect("tts meta");
        std::fs::write(
            models.join("codec.json"),
            serde_json::to_vec(&codec_meta).expect("codec meta json"),
        )
        .expect("codec meta");
        std::fs::write(
            models.join("prompt.json"),
            serde_json::to_vec(&prompt_manifest).expect("prompt json"),
        )
        .expect("prompt manifest");
        for name in [
            "tokenizer.model",
            "prefill.onnx",
            "decode_step.onnx",
            "local_fixed.onnx",
            "global.data",
            "local.data",
            "encode.onnx",
            "encode.data",
            "decode_full.onnx",
            "decode.data",
        ] {
            std::fs::write(models.join(name), [0u8]).expect("asset");
        }
        std::fs::write(voices.join("custom.wav"), [0u8; 44]).expect("reference wav");
        dir
    }

    fn moss_tts_manifest() -> Value {
        json!({
            "schema": 1,
            "kind": "plugin",
            "id": "kivai_tts_moss_nano",
            "name": "本地配音（MOSS-TTS-Nano）",
            "version": "0.1.0",
            "description": "MOSS-TTS-Nano 本地配音模型。",
            "icon": "",
            "actions": [],
            "capabilities": ["voice.output"],
            "tts": {
                "engine": "moss-nano",
                "voices": [
                    { "id": "Junhao", "label": "CN 欢迎关注模思智能", "default": true },
                    { "id": "custom", "label": "自定义", "referenceAudio": "voices/custom.wav" }
                ],
                "ttsMeta": "models/tts.json",
                "codecMeta": "models/codec.json",
                "promptManifest": "models/prompt.json",
                "tokenizer": "models/tokenizer.model",
                "prefill": "models/prefill.onnx",
                "decodeStep": "models/decode_step.onnx",
                "localFixedSampledFrame": "models/local_fixed.onnx",
                "globalData": "models/global.data",
                "localData": "models/local.data",
                "codecEncode": "models/encode.onnx",
                "codecEncodeData": "models/encode.data",
                "codecDecode": "models/decode_full.onnx",
                "codecDecodeData": "models/decode.data",
                "sampleRate": 48000,
                "sha256": {
                    "prefill": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "voice:custom": "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789"
                }
            }
        })
    }

    #[test]
    fn a_moss_tts_plugin_parses_its_model_block() {
        let dir = moss_tts_dir("ok");
        let m = parse(
            &serde_json::to_vec(&moss_tts_manifest()).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect("MOSS 配音插件合法");
        assert!(m.has_capability(Capability::VoiceOutput));
        let tts = m.tts.expect("tts 块");
        assert_eq!(tts.engine(), "moss-nano");
        assert_eq!(tts.voices().len(), 2);
        assert_eq!(tts.voices()[0].id, "Junhao");
        assert!(tts.voices()[0].reference_audio.is_none());
        assert_eq!(
            tts.voices()[1].reference_audio.as_deref(),
            Some("voices/custom.wav")
        );
        assert_eq!(tts.sample_rate(), 48000);
        assert!(!tts.supports_speed());
        assert_eq!(tts.timeout_secs(), 600);
        assert_eq!(tts.idle_ttl_secs(), Some(300));
        assert_eq!(tts.required_files().len(), 14);
        assert!(tts.matcha().is_none());
        let moss = tts.moss_nano().expect("moss spec");
        assert_eq!(moss.sample_rate, 48000);
        assert_eq!(moss.variant, "default");
        assert_eq!(tts.moss_variant(), Some("default"));
        assert!(!tts.voice_clone());
        assert!(tts.supports_reference_audio());
        assert_eq!(moss.sha256.len(), 2);
        // 小写化后的哈希。
        assert_eq!(
            tts.sha256().get("voice:custom").map(String::as_str),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tts_voice_clone_is_moss_nano_only() {
        let dir = moss_tts_dir("clone");
        let mut value = moss_tts_manifest();
        value["tts"]["voiceClone"] = json!(true);
        let m = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect("MOSS 配音插件可以声明 voiceClone");
        let tts = m.tts.expect("tts 块");
        assert!(tts.voice_clone());
        assert!(tts.supports_reference_audio());
        let _ = std::fs::remove_dir_all(&dir);

        let dir = tts_dir("clone-matcha");
        let mut value: Value = serde_json::from_slice(&tts_manifest()).expect("json");
        value["tts"]["voiceClone"] = json!(true);
        let err = parse(
            &serde_json::to_vec(&value).expect("json"),
            ExtensionKind::Plugin,
            &dir,
        )
        .expect_err("matcha 不能开启 voiceClone");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("voiceClone"), "unexpected: {}", err.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moss_tts_manifest_rejects_bad_shapes_and_files() {
        let dir = moss_tts_dir("errors");
        let parse_value = |value: &Value| {
            parse(
                &serde_json::to_vec(value).expect("json"),
                ExtensionKind::Plugin,
                &dir,
            )
        };

        let mut value = moss_tts_manifest();
        value["tts"]["bogus"] = json!(1);
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_MANIFEST_JSON");

        let mut value = moss_tts_manifest();
        value["tts"].as_object_mut().unwrap().remove("globalData");
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_MANIFEST_JSON");

        let mut value = moss_tts_manifest();
        value["tts"]["engine"] = json!("other");
        let err = parse_value(&value).unwrap_err();
        assert_eq!(err.code, "EXT_TTS_ENGINE_UNKNOWN");
        assert!(err.message.contains("moss-nano"), "unexpected: {}", err.message);

        let mut value = moss_tts_manifest();
        value["tts"]["tokenizer"] = json!("models/tokenizer.txt");
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_TTS_PATH_INVALID");

        let mut value = moss_tts_manifest();
        value["tts"]["sampleRate"] = json!(24000);
        let err = parse_value(&value).unwrap_err();
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("48000"), "unexpected: {}", err.message);

        let mut value = moss_tts_manifest();
        value["tts"]["voices"][1]["referenceAudio"] = json!("../outside.wav");
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_TTS_PATH_INVALID");

        let mut value = moss_tts_manifest();
        value["tts"]["voices"][1]["referenceAudio"] = json!("voices/missing.wav");
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_TTS_PATH_INVALID");

        let mut value = moss_tts_manifest();
        value["tts"]["voices"].as_array_mut().unwrap().push(json!({ "id": "Ghost" }));
        let err = parse_value(&value).unwrap_err();
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("Ghost"), "unexpected: {}", err.message);

        let mut value = moss_tts_manifest();
        value["tts"]["sha256"]["voice:Junhao"] = json!(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_TTS_INVALID");

        let mut value = moss_tts_manifest();
        value["tts"]["sha256"]["bogus"] = json!(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_TTS_INVALID");

        // 外部 .data 与 .onnx 不在同一个目录。
        let other = dir.join("weights");
        std::fs::create_dir_all(&other).expect("weights dir");
        std::fs::write(other.join("global.data"), [0u8]).expect("moved data");
        let mut value = moss_tts_manifest();
        value["tts"]["globalData"] = json!("weights/global.data");
        let err = parse_value(&value).unwrap_err();
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("同一个目录"), "unexpected: {}", err.message);

        // 声明了文件但磁盘上缺失。
        std::fs::remove_file(dir.join("models/local.data")).expect("remove local data");
        let value = moss_tts_manifest();
        assert_eq!(parse_value(&value).unwrap_err().code, "EXT_TTS_PATH_INVALID");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hex64(ch: char) -> String {
        ch.to_string().repeat(64)
    }

    fn moss_variants_dir(tag: &str) -> std::path::PathBuf {
        let dir = moss_tts_dir(tag);
        for name in ["int8", "official"] {
            let sub = dir.join("models").join(name);
            std::fs::create_dir_all(&sub).expect("variant dir");
            for file in [
                "prefill.onnx",
                "decode_step.onnx",
                "local_fixed.onnx",
                "global.data",
                "local.data",
            ] {
                std::fs::write(sub.join(file), [1u8]).expect("variant asset");
            }
        }
        dir
    }

    fn moss_multi_variant_manifest() -> Value {
        json!({
            "schema": 1,
            "kind": "plugin",
            "id": "kivai_tts_moss_nano",
            "name": "本地配音（MOSS-TTS-Nano）",
            "version": "0.1.0",
            "description": "MOSS-TTS-Nano 本地配音模型。",
            "icon": "",
            "actions": [],
            "capabilities": ["voice.output"],
            "tts": {
                "engine": "moss-nano",
                "voices": [
                    { "id": "Junhao", "label": "CN 欢迎关注模思智能", "default": true }
                ],
                "ttsMeta": "models/tts.json",
                "codecMeta": "models/codec.json",
                "promptManifest": "models/prompt.json",
                "tokenizer": "models/tokenizer.model",
                "codecEncode": "models/encode.onnx",
                "codecEncodeData": "models/encode.data",
                "codecDecode": "models/decode_full.onnx",
                "codecDecodeData": "models/decode.data",
                "variants": {
                    "int8": {
                        "prefill": "models/int8/prefill.onnx",
                        "decodeStep": "models/int8/decode_step.onnx",
                        "localFixedSampledFrame": "models/int8/local_fixed.onnx",
                        "globalData": "models/int8/global.data",
                        "localData": "models/int8/local.data",
                        "sha256": { "prefill": hex64('a'), "globalData": hex64('b') }
                    },
                    "official": {
                        "prefill": "models/official/prefill.onnx",
                        "decodeStep": "models/official/decode_step.onnx",
                        "localFixedSampledFrame": "models/official/local_fixed.onnx",
                        "globalData": "models/official/global.data",
                        "localData": "models/official/local.data",
                        "sha256": { "prefill": hex64('c'), "globalData": hex64('d') }
                    }
                },
                "sampleRate": 48000,
                "sha256": { "ttsMeta": hex64('e') }
            }
        })
    }

    #[test]
    fn moss_tts_variants_pick_configured_one_and_default_to_int8() {
        let dir = moss_variants_dir("variants");
        let parse_value = |value: &Value| {
            parse(
                &serde_json::to_vec(value).expect("json"),
                ExtensionKind::Plugin,
                &dir,
            )
        };

        // 不写 variant：默认 int8，只用 int8 的路径和哈希。
        let m = parse_value(&moss_multi_variant_manifest()).expect("多版本清单合法");
        let tts = m.tts.expect("tts 块");
        let moss = tts.moss_nano().expect("moss spec");
        assert_eq!(tts.moss_variant(), Some("int8"));
        assert_eq!(moss.variant, "int8");
        assert_eq!(moss.prefill, "models/int8/prefill.onnx");
        assert_eq!(moss.local_data, "models/int8/local.data");
        assert_eq!(moss.codec_encode, "models/encode.onnx");
        let a = hex64('a');
        let e = hex64('e');
        let c = hex64('c');
        assert_eq!(moss.sha256.get("prefill").map(String::as_str), Some(a.as_str()));
        assert_eq!(moss.sha256.get("ttsMeta").map(String::as_str), Some(e.as_str()));
        assert_eq!(moss.sha256.len(), 3, "只合并选中变体 + 公共文件");
        assert!(!moss.sha256.contains_key("localData"));
        let files: Vec<&str> = tts.required_files().into_iter().map(|(_, p)| p).collect();
        assert!(files.contains(&"models/int8/prefill.onnx"));
        assert!(!files.contains(&"models/official/prefill.onnx"));

        // 明确写 official：切到官方版路径和哈希。
        let mut value = moss_multi_variant_manifest();
        value["tts"]["variant"] = json!("official");
        let m = parse_value(&value).expect("official 合法");
        let tts = m.tts.expect("tts 块");
        let moss = tts.moss_nano().expect("moss spec");
        assert_eq!(tts.moss_variant(), Some("official"));
        assert_eq!(moss.variant, "official");
        assert_eq!(moss.prefill, "models/official/prefill.onnx");
        assert_eq!(moss.global_data, "models/official/global.data");
        assert_eq!(moss.sha256.get("prefill").map(String::as_str), Some(c.as_str()));
        assert!(!moss.sha256.contains_key("globalData") || moss.sha256["globalData"] != hex64('b'));
        let files: Vec<&str> = tts.required_files().into_iter().map(|(_, p)| p).collect();
        assert!(files.contains(&"models/official/prefill.onnx"));
        assert!(!files.contains(&"models/int8/prefill.onnx"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moss_tts_missing_variant_files_are_reported_not_rejected() {
        let dir = moss_variants_dir("missing");
        let parse_value = |value: &Value| {
            parse(
                &serde_json::to_vec(value).expect("json"),
                ExtensionKind::Plugin,
                &dir,
            )
        };

        // 选中的 official 整个目录删掉：清单照样合法，required_files 指出缺哪个。
        std::fs::remove_dir_all(dir.join("models/official")).expect("remove official");
        let mut value = moss_multi_variant_manifest();
        value["tts"]["variant"] = json!("official");
        let m = parse_value(&value).expect("选中的变体缺文件不拒包");
        let tts = m.tts.expect("tts 块");
        assert_eq!(tts.moss_variant(), Some("official"));
        let missing: Vec<&str> = tts
            .required_files()
            .into_iter()
            .filter(|(_, p)| !dir.join(p).is_file())
            .map(|(label, _)| label)
            .collect();
        assert!(missing.contains(&"Prefill 模型"), "missing: {missing:?}");
        assert!(missing.contains(&"全局权重"), "missing: {missing:?}");
        assert!(missing.contains(&"Local 权重"), "missing: {missing:?}");
        assert!(!missing.contains(&"分词器"), "公共文件还在");
        assert!(!missing.contains(&"Codec 解码模型"), "公共文件还在");

        // 没选中的 int8 也删掉：选 official 时完全不受影响（两套都缺仍可加载）。
        std::fs::remove_dir_all(dir.join("models/int8")).expect("remove int8");
        parse_value(&value).expect("未选中的变体缺失不影响");
        let m = parse_value(&value).expect("两套变体都缺也不拒包");
        let tts = m.tts.expect("tts 块");
        assert_eq!(tts.moss_variant(), Some("official"));
        let missing: Vec<&str> = tts
            .required_files()
            .into_iter()
            .filter(|(_, p)| !dir.join(p).is_file())
            .map(|(label, _)| label)
            .collect();
        assert!(missing.contains(&"Prefill 模型"), "missing: {missing:?}");

        // 配置错仍然拒绝：变体名不存在、默认 int8 不存在、变体名不合法、混写平铺字段。
        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["variant"] = json!("fp16");
        let err = parse_value(&bad).expect_err("未知变体应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(
            err.message.contains("int8") && err.message.contains("official"),
            "unexpected: {}",
            err.message
        );

        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["variants"]
            .as_object_mut()
            .expect("object")
            .remove("int8");
        let err = parse_value(&bad).expect_err("不写 variant 但缺 int8 应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("official"), "unexpected: {}", err.message);

        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["variants"]["Official"] = bad["tts"]["variants"]["official"].clone();
        let err = parse_value(&bad).expect_err("大写变体名应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");

        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["prefill"] = json!("models/int8/prefill.onnx");
        let err = parse_value(&bad).expect_err("平铺字段混写应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("tts.variants"), "unexpected: {}", err.message);

        // 缺 variants 时写 variant 要拒绝。
        let mut with_variant = moss_multi_variant_manifest();
        let tts = with_variant["tts"].as_object_mut().expect("tts object");
        tts.remove("variants");
        tts.insert("variant".into(), json!("official"));
        for key in ["prefill", "decodeStep", "localFixedSampledFrame", "globalData", "localData"] {
            let path = match key {
                "prefill" => "models/int8/prefill.onnx",
                "decodeStep" => "models/int8/decode_step.onnx",
                "localFixedSampledFrame" => "models/int8/local_fixed.onnx",
                "globalData" => "models/int8/global.data",
                _ => "models/int8/local.data",
            };
            tts.insert(key.into(), json!(path));
        }
        let err = parse_value(&with_variant).expect_err("旧形状写 variant 应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("tts.variants"), "unexpected: {}", err.message);

        // sha 键分域：顶层不认语言模型键，变体里不认公共文件键。
        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["sha256"]["prefill"] = json!(hex64('a'));
        let err = parse_value(&bad).expect_err("顶层写语言模型 sha 应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("variants"), "unexpected: {}", err.message);

        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["variants"]["int8"]["sha256"]["ttsMeta"] = json!(hex64('a'));
        let err = parse_value(&bad).expect_err("变体里写公共 sha 应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("5 个语言模型"), "unexpected: {}", err.message);

        // 外部权重和 .onnx 不在同一目录仍然拒绝（不存在的文件也查目录）。
        let mut bad = moss_multi_variant_manifest();
        bad["tts"]["variants"]["official"]["globalData"] = json!("models/official/sub/global.data");
        let err = parse_value(&bad).expect_err("权重跨目录应拒绝");
        assert_eq!(err.code, "EXT_TTS_INVALID");
        assert!(err.message.contains("同一个目录"), "unexpected: {}", err.message);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
