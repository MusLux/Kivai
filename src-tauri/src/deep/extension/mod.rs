//! 扩展运行时。
//!
//! 扩展不是可执行文件，也不是跑在 Kivai 主窗口里的 JS：它是一份 `extension.json`，
//! 加上（工具才有的）`ui/` 静态页。真正的读写/HTTP 全部由这里执行，模型看到的是
//! 和原生工具同一种 `Tool`。工具窗口只是这个运行时的界面壳。
//!
//! 分块：
//! - [`manifest`]：解析、校验、把清单上限压到宿主硬顶以内；
//! - [`discovery`]：从外部关联/全局扩展目录/安装目录发现包，处理遮蔽与重复；
//! - [`action`]：把一个动作适配成 `Tool`（确认、风险、限额、执行）；
//! - [`host`]：工具窗口、管理器列表和 `kivai-ext` 协议；
//! - [`store`]：插件开关、模块归属、标题栏关联、扩展存储的库表读写；
//! - [`capability`]：能力授权（用户允许这个包碰哪些宿主能力）；
//! - [`visibility`]：模型可见性（用户逐动作决定给不给模型看）；
//! - [`policy`]：确认策略（用户授权哪些确认框可以不再弹）；
//! - [`authoring`]：`/et` / `/ep` 命令这一轮追加给模型的创作说明。
//!
//! 开元扩展不是另一套东西：它们就是安装目录 `ExtensionTool` / `ExtensionPlugin`
//! 下的普通包，由同一套发现、清单、模块和界面处理；唯一的区别是管理器不允许
//! 修改。MCP 的运行时仍在 `deep::mcp`：插件用清单里的 `mcp` 块声明一台本地
//! 服务器（[`runtime::mcp_servers`]），工具用公开能力 `mcp.manage` 拿到配置桥；
//! `mcp.connect` 已废弃。

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, RwLock};

pub mod action;
pub mod appearance;
pub mod authoring;
pub mod builtin_config;
pub mod capability;
pub mod discovery;
pub mod host;
pub mod manifest;
pub mod policy;
pub mod runtime;
pub mod store;
pub mod titlebar_default;
pub mod visibility;

/// 给模型读的**扩展声明摘要**：扩展能声明什么、两张表怎么分、外观能力的边界。
///
/// 2026-11-30 的 C 阶段起，这段**不再常驻** system prompt，而是由
/// `kivai_extension_doc` 的 `summary` 按需返回（见 `deep::tools::extension_doc`）。
/// 常驻的那一行只告诉模型「扩展属于深度AI、有文档可读」；完整能力摘要和格式
/// 等模型真要写包、或用户真问到扩展能力时再读。
///
/// 这段和「这一轮能不能写/调用扩展」是两件事（2026-11-05 用户定的）：
///
/// - **摘要本身只说能力边界**——不代表这一轮有工具；能不能写、能不能调用由
///   当前权限和开关另行决定；
/// - **写扩展才看权限和开关**——那部分由 `deep::prompt` 按当前档位另说，判据在
///   `Workspace::guard_extension_write`（深度AI 关着时拒绝写 `ExtensionTool` /
///   `ExtensionPlugin`）和 `Tool::required_mode`（文件工具在仅可查看下根本不在表里）。
///
/// 两段必须分开写：合成一段的话，模型会从「现在不能写」推出「没有这个能力」，
/// 正是最开始那次「问能不能改外观，它说不知道」的来源。
pub const DECLARATION_NOTE: &str = "\
## 扩展声明

这一段说的是 Kivai 扩展**能声明什么**，不是这一轮你能创建、修改或调用什么；
能不能写、能不能调用由当前权限和开关另行决定。用户问「Kivai 能不能做某件事」时，
先按这里的边界回答，不要因为这一轮没有扩展工具就说「不知道」或「没有这个能力」。

**完整格式**（每个字段、校验规则、示例）用同一个工具的 `format` / `schema` 读；
下面只是摘要。

- 扩展分**工具**（有界面，`kind: tool`）和**插件**（没有界面，`kind: plugin`）；
  清单文件是 `extension.json`。开元内置包和用户自建包权限相同，区别只在管理器
  允不允许改。
- 清单里有两张表，别混：
  - `capabilities[]` 声明**宿主能力**：`fs.read` / `fs.write` / `process.run` /
    `process.shell` / `app.launch` / `app.open` / `ui.inspect` / `ui.control` /
    `screen.capture` / `output.write` / `net.http` / `mcp.manage` /
    `appearance.apply` / `policy.auto_approve` / `voice.input` / `ocr.text` /
    `voice.output`（`mcp.connect` 已废弃，`appearance.apply` 已不需要，旧包仍能
    加载）；`voice.input` / `ocr.text` / `voice.output` 只给插件，分别必须配
    `voice` / `ocr` / `tts` 块（`tts.engine` 是 `matcha` 或 `moss-nano`，字段形状
    按引擎不同，用工具的 `schema` 看完整定义）；
  - `actions[].exec` 只有 `file_read` / `file_write` / `http` / `native` / `run`
    五种**执行方式**。五种是动作的执行方式，不是扩展能力的全部；动作会自动
    申请对应的宿主能力。
- **界面外观**：你本身没有直接改 Kivai 界面外观的工具。能做这件事的是扩展工具：
  工具界面直接可以调用 `kivai.appearance.*` 给主窗口换背景图、字体和几档透明度，
  不需要在清单里声明能力，也不会弹授权框（旧清单里的 `appearance.apply` 仍能加载，
  但已不起作用）——**不能**改文案、按钮、布局或主题色。用户问「能不能改外观」时
  按这个边界如实回答；要做，得先打开深度AI，再发 `/et` 让你写一个外观工具，写包
  还要求「默认权限」或更高。
";

/// 当前打开着窗口的扩展 id。
///
/// `requires_window: true` 的模型动作只在窗口打开时进工具表；窗口关掉之后，
/// 即使模型手里还攥着上一轮的工具名，`run` 也会用这个集合再拒一次——
/// 工具表是一轮开始时拍的快照，窗口却可以在同一轮里被用户关掉。
#[derive(Clone, Default)]
pub struct WindowRegistry {
    inner: Arc<RwLock<HashSet<String>>>,
}

impl WindowRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&self, id: &str) {
        if let Ok(mut set) = self.inner.write() {
            set.insert(id.to_string());
        }
    }

    pub fn close(&self, id: &str) {
        if let Ok(mut set) = self.inner.write() {
            set.remove(id);
        }
    }

    pub fn is_open(&self, id: &str) -> bool {
        // 锁中毒只可能是另一个线程 panic 过。窗口状态这一层选 fail-closed：
        // 说不清有没有窗口，就当没有，动作拒掉。
        match self.inner.read() {
            Ok(set) => set.contains(id),
            Err(_) => false,
        }
    }
}

/// 带错误码的扩展错误。
///
/// 错误码是给界面和测试用的稳定标识，`message` 是给人看的说明。码表见
/// `docs/extension-format.md` §9；新增码要同步文档。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtError {
    pub code: &'static str,
    pub message: String,
}

impl ExtError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ExtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ExtError {}

impl From<ExtError> for String {
    fn from(e: ExtError) -> Self {
        e.to_string()
    }
}
