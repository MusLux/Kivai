//! `kivai_ui_*` 的公共层：窗口/控件目标的**精确匹配**、限额、渲染，以及把
//! UI Automation 关进 `spawn_blocking` 的那层包装。
//!
//! ## 定位只做精确匹配
//!
//! 窗口标题、控件名、控件类型、AutomationId、类名，全部按**逐字相等**比较
//! （字符串统一转小写，所以大小写不敏感；但绝不 contains / 前缀 / 模糊）。
//! 一个目标匹配到 0 个就是失败并叫模型先列；匹配到多个也是失败并列出候选。
//! 这一层没有「差不多就点它」的代码路径——确认框里描述的那个身份，就是执行时
//! 重新解析出来的那个身份。
//!
//! ## COM 只在 blocking 线程里活
//!
//! UI Automation 是阻塞的、线程亲和的 COM API。所有调用都塞进
//! [`with_ui`]：`UIAutomation` 在 `spawn_blocking` 的闭包里创建、使用、销毁，
//! 指针一个都不带出来，也不跨 `.await`。外层再用 `tokio::time::timeout` 限时，
//! 并给闭包一个子取消令牌，让遍历循环能在下一个检查点退出。
//!
//! **超时不能强杀那次跨进程调用**：`spawn_blocking` 里的线程没法被 abort，
//! 超时只是 Kivai 这边不等了。所以超时文案要如实说「系统里那次调用可能还在跑」，
//! 并让模型别连续重试。
//!
//! ## 路径是同一把尺子量出来的
//!
//! `path` 是从窗口根节点开始、按**控制视图**子节点顺序编的下标。列控件和按路径
//! 找控件用的是同一个 walker、同一种遍历顺序；这是「列出来的 path 能直接交给
//! `kivai_ui_act`」的前提。过滤条件只决定某一行摆不摆出来，**不改变下标编号**。

pub mod act;
pub mod controls;
pub mod wait;
pub mod windows;

use super::ToolFailure;
use crate::deep::confirm::{Ask, AskKind, AutoScope, RoundGrant};
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uiautomation::types::ControlType;
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

/// 所有 UI 工具共用的上限。和 `tools::limits` 一样：放一处，改的时候只想一次。
pub mod limits {
    use std::time::Duration;

    /// 一次最多列多少个顶层窗口。
    pub const WINDOWS: usize = 80;
    /// 控件树默认列几层（窗口本身是第 0 层）。
    pub const DEPTH_DEFAULT: usize = 3;
    /// 控件树最多能列几层。再深就不像「看一眼界面」了。
    pub const DEPTH_MAX: usize = 6;
    /// 一次最多输出多少个控件节点。
    pub const NODES: usize = 250;
    /// 一次遍历最多看多少个控件。防的是「结果数封顶了、遍历却还在跑」。
    pub const VISITS: usize = 5_000;
    /// 按名字找控件时最多下潜几层。
    pub const SEARCH_DEPTH: usize = 8;
    /// 单个窗口标题 / 控件名的字节上限。
    pub const NAME_BYTES: usize = 1024;
    /// `set_value` 一次最多设多少字节。
    pub const VALUE_BYTES: usize = 4 * 1024;
    /// `send_keys` 一次最多发多少字节。
    pub const KEYS_BYTES: usize = 2 * 1024;
    /// `path` 最多多少段。
    pub const PATH_DEPTH: usize = 12;
    /// 失败时最多列多少个候选。
    pub const CANDIDATES: usize = 10;

    /// 一次界面动作默认等多久（点完就返回，通常远用不到）。
    pub const ACT_TIMEOUT: Duration = Duration::from_secs(10);
    /// 列窗口 / 列控件默认等多久。
    pub const LIST_TIMEOUT: Duration = Duration::from_secs(15);
    /// 等待工具默认等多久。
    pub const WAIT_DEFAULT: Duration = Duration::from_secs(8);
    /// 等待工具最多等多久。
    pub const WAIT_MAX: Duration = Duration::from_secs(30);
    /// 所有 UI 工具的超时上限。
    pub const TIMEOUT_MAX: Duration = Duration::from_secs(30);
}

/// 用户中断时统一用这一句。和文件工具那边的语气一致：说清「没做的不会再做」。
pub const INTERRUPTED: &str =
    "用户中断了这次界面操作。还没执行的部分不会执行；已经执行的那一下无法撤销。";

/// 一个窗口要满足的条件。标题必填，PID 可选；两个都按精确匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowQuery {
    /// 逐字（大小写不敏感）的窗口标题。
    pub title: String,
    /// 可选。标题相同但进程不同时用它区分。
    pub pid: Option<u32>,
}

impl WindowQuery {
    pub fn matches(&self, info: &ElementInfo) -> bool {
        eq_name(&self.title, &info.title) && self.pid.map_or(true, |pid| pid == info.pid)
    }

    /// 给错误信息和确认框用的一行描述。
    pub fn label(&self) -> String {
        match self.pid {
            Some(pid) => format!("标题={:?}，pid={pid}", self.title),
            None => format!("标题={:?}", self.title),
        }
    }
}

/// 一个控件要满足的条件。
///
/// 至少要给 `name` / `automation_id` / `path` 之一（[`Self::is_identifying`]）：
/// 只给类型或类名的话，一个窗口里能匹配到几十个控件，那等于没定位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlQuery {
    /// 逐字（大小写不敏感）的控件名。
    pub name: Option<String>,
    pub control_type: Option<ControlType>,
    /// 逐字（大小写不敏感）。
    pub automation_id: Option<String>,
    /// 逐字（大小写不敏感）。
    pub class_name: Option<String>,
    /// 从窗口根节点开始的子控件下标路径（未过滤的全部子控件编号）。
    pub path: Option<Vec<usize>>,
}

impl ControlQuery {
    pub fn is_identifying(&self) -> bool {
        self.name.is_some() || self.automation_id.is_some() || self.path.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.control_type.is_none()
            && self.automation_id.is_none()
            && self.class_name.is_none()
            && self.path.is_none()
    }

    pub fn matches(&self, info: &ElementInfo) -> bool {
        self.name
            .as_deref()
            .map_or(true, |name| eq_name(name, &info.title))
            && self
                .control_type
                .map_or(true, |ty| info.control_type == Some(ty))
            && self
                .automation_id
                .as_deref()
                .map_or(true, |id| eq_name(id, &info.automation_id))
            && self
                .class_name
                .as_deref()
                .map_or(true, |class| eq_name(class, &info.class_name))
            && self
                .path
                .as_ref()
                .map_or(true, |path| path == &info.path)
    }

    /// 一行「按什么条件找」。错误信息和确认框共用。
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(name) = &self.name {
            parts.push(format!("name={name:?}"));
        }
        if let Some(ty) = self.control_type {
            parts.push(format!("control_type={}", control_type_name(ty)));
        }
        if let Some(id) = &self.automation_id {
            parts.push(format!("automation_id={id:?}"));
        }
        if let Some(class) = &self.class_name {
            parts.push(format!("class={class:?}"));
        }
        if let Some(path) = &self.path {
            parts.push(format!("path={}", fmt_path(path)));
        }
        if parts.is_empty() {
            "（没有条件）".to_string()
        } else {
            parts.join("，")
        }
    }
}

/// 窗口/控件抓下来的纯数据。渲染和匹配都不碰 COM，所以能离线测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementInfo {
    /// 窗口本身是空路径；控件是从窗口根开始的子节点下标。
    pub path: Vec<usize>,
    /// 窗口的标题；控件上就是 UIA 的 `Name`（按钮文字、输入框前面的标签等）。
    /// 两者共用一个字段，是因为匹配和展示都只需要「它叫什么」这一件事。
    pub title: String,
    pub control_type: Option<ControlType>,
    pub automation_id: String,
    pub class_name: String,
    pub enabled: bool,
    pub offscreen: bool,
    /// left, top, right, bottom（UIA 的物理坐标，只用来展示，不做坐标点击）。
    pub rect: (i32, i32, i32, i32),
    pub pid: u32,
    pub hwnd: Option<String>,
}

impl ElementInfo {
    fn type_name(&self) -> &'static str {
        match self.control_type {
            Some(ty) => control_type_name(ty),
            None => "Unknown",
        }
    }
}

/// 一个查找结果。`Many` 里只留最多 [`limits::CANDIDATES`] 个候选。
pub enum Lookup<T> {
    One(T),
    None,
    Many(Vec<ElementInfo>),
}

/// 字符串的比较只有这一处：两边转小写后**完全相等**。
///
/// 不做 `contains`、不做前缀、不做相似度。界面上叫「搜索」和「搜索框」是两个
/// 不同的控件；模型把名字写短了就该失败，然后回去列一次。
pub fn eq_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `ControlType` 只有 `Debug`，没有 `Display`；变体名本身就是 UIA 的英文类型名。
pub fn control_type_name(ty: ControlType) -> &'static str {
    match ty {
        ControlType::Button => "Button",
        ControlType::Calendar => "Calendar",
        ControlType::CheckBox => "CheckBox",
        ControlType::ComboBox => "ComboBox",
        ControlType::Edit => "Edit",
        ControlType::Hyperlink => "Hyperlink",
        ControlType::Image => "Image",
        ControlType::ListItem => "ListItem",
        ControlType::List => "List",
        ControlType::Menu => "Menu",
        ControlType::MenuBar => "MenuBar",
        ControlType::MenuItem => "MenuItem",
        ControlType::ProgressBar => "ProgressBar",
        ControlType::RadioButton => "RadioButton",
        ControlType::ScrollBar => "ScrollBar",
        ControlType::Slider => "Slider",
        ControlType::Spinner => "Spinner",
        ControlType::StatusBar => "StatusBar",
        ControlType::Tab => "Tab",
        ControlType::TabItem => "TabItem",
        ControlType::Text => "Text",
        ControlType::ToolBar => "ToolBar",
        ControlType::ToolTip => "ToolTip",
        ControlType::Tree => "Tree",
        ControlType::TreeItem => "TreeItem",
        ControlType::Custom => "Custom",
        ControlType::Group => "Group",
        ControlType::Thumb => "Thumb",
        ControlType::DataGrid => "DataGrid",
        ControlType::DataItem => "DataItem",
        ControlType::Document => "Document",
        ControlType::SplitButton => "SplitButton",
        ControlType::Window => "Window",
        ControlType::Pane => "Pane",
        ControlType::Header => "Header",
        ControlType::HeaderItem => "HeaderItem",
        ControlType::Table => "Table",
        ControlType::TitleBar => "TitleBar",
        ControlType::Separator => "Separator",
        ControlType::SemanticZoom => "SemanticZoom",
        ControlType::AppBar => "AppBar",
    }
}

/// 把模型写的控件类型（大小写不敏感）解析成枚举。
pub fn parse_control_type(raw: &str) -> Result<ControlType, ToolFailure> {
    let lower = raw.trim().to_lowercase();
    let ty = match lower.as_str() {
        "button" => ControlType::Button,
        "calendar" => ControlType::Calendar,
        "checkbox" => ControlType::CheckBox,
        "combobox" => ControlType::ComboBox,
        "edit" => ControlType::Edit,
        "hyperlink" => ControlType::Hyperlink,
        "image" => ControlType::Image,
        "listitem" => ControlType::ListItem,
        "list" => ControlType::List,
        "menu" => ControlType::Menu,
        "menubar" => ControlType::MenuBar,
        "menuitem" => ControlType::MenuItem,
        "progressbar" => ControlType::ProgressBar,
        "radiobutton" => ControlType::RadioButton,
        "scrollbar" => ControlType::ScrollBar,
        "slider" => ControlType::Slider,
        "spinner" => ControlType::Spinner,
        "statusbar" => ControlType::StatusBar,
        "tab" => ControlType::Tab,
        "tabitem" => ControlType::TabItem,
        "text" => ControlType::Text,
        "toolbar" => ControlType::ToolBar,
        "tooltip" => ControlType::ToolTip,
        "tree" => ControlType::Tree,
        "treeitem" => ControlType::TreeItem,
        "custom" => ControlType::Custom,
        "group" => ControlType::Group,
        "thumb" => ControlType::Thumb,
        "datagrid" => ControlType::DataGrid,
        "dataitem" => ControlType::DataItem,
        "document" => ControlType::Document,
        "splitbutton" => ControlType::SplitButton,
        "window" => ControlType::Window,
        "pane" => ControlType::Pane,
        "header" => ControlType::Header,
        "headeritem" => ControlType::HeaderItem,
        "table" => ControlType::Table,
        "titlebar" => ControlType::TitleBar,
        "separator" => ControlType::Separator,
        "semanticzoom" => ControlType::SemanticZoom,
        "appbar" => ControlType::AppBar,
        _ => {
            return Err(ToolFailure::failed(format!(
                "不认识的控件类型「{raw}」。只认 UI Automation 的英文类型名（大小写不敏感），\
                 例如 Button、Edit、MenuItem、ListItem、Text、Pane、Window。\
                 先用 kivai_ui_controls 列出控件，照着 type 抄。"
            )));
        }
    };
    Ok(ty)
}

// ───────────────────────── 参数解析 ─────────────────────────

fn checked_opt_str(obj: &Value, key: &str) -> Result<Option<String>, ToolFailure> {
    let Some(value) = obj.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err(ToolFailure::failed(format!(
            "参数 {key} 该是一个字符串，收到的是 {value}。"
        )));
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > limits::NAME_BYTES {
        return Err(ToolFailure::failed(format!(
            "参数 {key} 有 {} 字节，太长了（上限 {}）。窗口标题/控件名不会这么长。",
            text.len(),
            limits::NAME_BYTES
        )));
    }
    Ok(Some(text.to_string()))
}

fn parse_pid(args: &Value) -> Result<Option<u32>, ToolFailure> {
    let Some(value) = args.get("pid") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(n) = value.as_u64() else {
        return Err(ToolFailure::failed(format!(
            "pid 该是一个非负整数，收到的是 {value}。窗口号用 kivai_ui_windows 看。"
        )));
    };
    if n == 0 {
        return Err(ToolFailure::failed("pid 不能是 0。"));
    }
    u32::try_from(n)
        .map(Some)
        .map_err(|_| ToolFailure::failed(format!("pid {n} 超出范围了。")))
}

/// 解析窗口条件。`window` 是标题（必填），`pid` 可选。
pub fn parse_window_query(args: &Value) -> Result<WindowQuery, ToolFailure> {
    let Some(value) = args.get("window") else {
        return Err(ToolFailure::failed(
            "缺参数 window（窗口标题）。先用 kivai_ui_windows 列出当前窗口，把标题逐字抄过来。",
        ));
    };
    let Some(title) = value.as_str() else {
        return Err(ToolFailure::failed(format!(
            "参数 window 该是一个字符串（窗口标题），收到的是 {value}。"
        )));
    };
    if title.trim().is_empty() {
        return Err(ToolFailure::failed("参数 window 是空的。"));
    }
    if title.len() > limits::NAME_BYTES {
        return Err(ToolFailure::failed(format!(
            "窗口标题有 {} 字节，太长了（上限 {}）。",
            title.len(),
            limits::NAME_BYTES
        )));
    }
    Ok(WindowQuery {
        // 标题**不 trim**：界面标题里很少有前后空格，但匹配必须对得上模型看到的
        // 那一份；真的要匹配带空格的标题时，trim 会让它永远匹配不到。
        title: title.to_string(),
        pid: parse_pid(args)?,
    })
}

fn parse_path(value: &Value) -> Result<Option<Vec<usize>>, ToolFailure> {
    let Some(value) = value.get("path") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(ToolFailure::failed(format!(
            "path 该是一个整数数组（子控件下标），收到的是 {value}。"
        )));
    };
    if items.is_empty() {
        return Err(ToolFailure::failed(
            "path 不能是空数组。要从窗口根开始找控件的话，别给 path，用 name / automation_id。",
        ));
    }
    if items.len() > limits::PATH_DEPTH {
        return Err(ToolFailure::failed(format!(
            "path 有 {} 段，太深了（上限 {}）。",
            items.len(),
            limits::PATH_DEPTH
        )));
    }
    let mut path = Vec::with_capacity(items.len());
    for item in items {
        let Some(index) = item.as_u64() else {
            return Err(ToolFailure::failed(format!(
                "path 里每一项都该是非负整数，收到的是 {item}。"
            )));
        };
        let index = usize::try_from(index)
            .map_err(|_| ToolFailure::failed(format!("path 里的下标 {index} 超出范围了。")))?;
        path.push(index);
    }
    Ok(Some(path))
}

/// 解析嵌套的 `control` 对象。缺省是 `None`；给了就必须能定位到唯一一个控件。
pub fn parse_control_arg(args: &Value) -> Result<Option<ControlQuery>, ToolFailure> {
    let Some(value) = args.get("control") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if !value.is_object() {
        return Err(ToolFailure::failed(format!(
            "control 该是一个对象（name / control_type / automation_id / class_name / path），\
             收到的是 {value}。"
        )));
    }
    let query = parse_control_fields(value)?;
    if !query.is_identifying() {
        return Err(ToolFailure::failed(format!(
            "control 至少要有 name、automation_id、path 之一。只给 {} 会匹配到一堆控件，\
             等于没定位。先用 kivai_ui_controls 列一次，拿到名字或 path。",
            query.label()
        )));
    }
    Ok(Some(query))
}

/// 解析控件筛选条件（列控件时用，不要求能唯一识别）。
pub fn parse_control_filter(args: &Value) -> Result<ControlQuery, ToolFailure> {
    parse_control_fields(args)
}

fn parse_control_fields(value: &Value) -> Result<ControlQuery, ToolFailure> {
    let control_type = match checked_opt_str(value, "control_type")? {
        Some(raw) => Some(parse_control_type(&raw)?),
        None => None,
    };
    Ok(ControlQuery {
        name: checked_opt_str(value, "name")?,
        control_type,
        automation_id: checked_opt_str(value, "automation_id")?,
        class_name: checked_opt_str(value, "class_name")?,
        path: parse_path(value)?,
    })
}

/// `timeout_ms`：正整数才认，给了就用（封顶），其它情况用默认值。
pub fn timeout_of(args: &Value, default: Duration, max: Duration) -> Duration {
    match args.get("timeout_ms").and_then(Value::as_u64) {
        Some(ms) if ms > 0 => Duration::from_millis(ms).min(max),
        _ => default,
    }
}

/// 列控件时的 `depth`：默认 3，夹在 1..=6。
pub fn depth_of(args: &Value) -> usize {
    match args.get("depth").and_then(Value::as_u64) {
        Some(n) if n > 0 => (n as usize).min(limits::DEPTH_MAX),
        _ => limits::DEPTH_DEFAULT,
    }
}

// ───────────────────────── 渲染 ─────────────────────────

fn fmt_path(path: &[usize]) -> String {
    format!(
        "[{}]",
        path.iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn window_line(info: &ElementInfo) -> String {
    format!(
        "title={:?} pid={} hwnd={} class={:?} type={} rect=({},{},{},{}) {} {}",
        info.title,
        info.pid,
        info.hwnd.as_deref().unwrap_or("-"),
        info.class_name,
        info.type_name(),
        info.rect.0,
        info.rect.1,
        info.rect.2,
        info.rect.3,
        if info.enabled { "enabled" } else { "disabled" },
        if info.offscreen { "offscreen" } else { "onscreen" },
    )
}

fn control_line(info: &ElementInfo) -> String {
    // 缩进只影响可读性，定位靠 path。
    let indent = "  ".repeat(info.path.len().saturating_sub(1));
    let mut line = format!(
        "{indent}{} {}",
        fmt_path(&info.path),
        info.type_name()
    );
    if !info.title.is_empty() {
        line.push_str(&format!(" name={:?}", info.title));
    }
    if !info.automation_id.is_empty() {
        line.push_str(&format!(" automation_id={:?}", info.automation_id));
    }
    if !info.class_name.is_empty() {
        line.push_str(&format!(" class={:?}", info.class_name));
    }
    line.push_str(&format!(
        " rect=({},{},{},{})",
        info.rect.0, info.rect.1, info.rect.2, info.rect.3
    ));
    if !info.enabled {
        line.push_str(" disabled");
    }
    if info.offscreen {
        line.push_str(" offscreen");
    }
    line
}

/// 列窗口的正文。调用方负责在 `items` 超过 [`limits::WINDOWS`] 时截断并说明。
pub fn render_windows(items: &[ElementInfo]) -> String {
    let mut out = format!("顶层窗口 {} 个：\n", items.len());
    for (i, info) in items.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", i + 1, window_line(info)));
    }
    out
}

/// 列控件的正文。`nodes` 已经按遍历顺序排好。
pub fn render_controls(
    window: &ElementInfo,
    nodes: &[ElementInfo],
    depth: usize,
    truncated: bool,
    visit_limited: bool,
    filter: &ControlQuery,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "窗口：title={:?} pid={} hwnd={} class={:?} type={}\n",
        window.title,
        window.pid,
        window.hwnd.as_deref().unwrap_or("-"),
        window.class_name,
        window.type_name()
    ));
    out.push_str(&format!("控件树（深度 {depth}；窗口本身是第 0 层）：\n"));
    if !filter.is_empty() {
        out.push_str(&format!(
            "过滤条件：{}（路径仍按未过滤的全部子控件编号）\n",
            filter.label()
        ));
    }
    if nodes.is_empty() {
        out.push_str("没有匹配的控件。\n");
    } else {
        for info in nodes {
            out.push_str(&control_line(info));
            out.push('\n');
        }
    }
    out.push_str(&format!("\n共列出 {} 个控件。\n", nodes.len()));
    if truncated {
        out.push_str(&format!(
            "达到上限 {} 个，后面的没有继续列；缩小 depth 或加过滤条件再看。\n",
            limits::NODES
        ));
    }
    if visit_limited {
        out.push_str(&format!(
            "遍历到上限 {} 个控件就停了，结果可能不全；缩小 depth 或加过滤条件。\n",
            limits::VISITS
        ));
    }
    out
}

/// 找到目标之后给人看的一小段：窗口一行、控件一行（有的话）。
///
/// 等待工具用它把「等到了」的东西摆给模型；行里的名字都走 `{:?}`，所以标题里
/// 带引号/换行也不会把输出的结构弄乱。
pub fn describe_found(window: &ElementInfo, control: Option<&ElementInfo>) -> String {
    let mut out = format!("窗口：{}\n", window_line(window));
    if let Some(control) = control {
        out.push_str(&format!("控件：{}\n", control_line(control)));
    }
    out
}

pub fn window_missing_text(query: &WindowQuery) -> String {
    format!(
        "没找到标题精确等于「{}」的窗口{}。标题必须逐字一致（大小写不敏感，空格也算），\
         不能只写一部分。先用 kivai_ui_windows 列出当前窗口，照着 title 抄；\
         同名窗口有好几个时，用 pid 指定。",
        query.title,
        query
            .pid
            .map(|pid| format!("（而且 pid={pid}）"))
            .unwrap_or_default(),
    )
}

pub fn many_windows_text(query: &WindowQuery, shown: &[ElementInfo]) -> String {
    let mut out = format!("有多个窗口都匹配 {}：\n", query.label());
    for info in shown {
        out.push_str(&format!("  - {}\n", window_line(info)));
    }
    out.push_str("在 pid 参数里指定是哪一个。");
    out
}

pub fn control_missing_text(query: &ControlQuery, window: &str) -> String {
    if query.path.is_some() {
        format!(
            "按 path={} 没走到控件，或者那个位置现在不是 {}。界面可能已经变了——\
             重新用 kivai_ui_controls 列一次，拿新的 path。",
            fmt_path(query.path.as_deref().unwrap_or(&[])),
            query.label()
        )
    } else {
        format!(
            "在窗口「{window}」里没找到控件（{}）。先用 kivai_ui_controls 列出这个窗口的控件，\
             照着 name / automation_id / type 抄；不要猜。",
            query.label()
        )
    }
}

pub fn many_controls_text(query: &ControlQuery, shown: &[ElementInfo]) -> String {
    let mut out = format!(
        "有多个控件都匹配（{}）。先用 kivai_ui_controls 看清楚，再给一个更精确的条件：\n",
        query.label()
    );
    for info in shown {
        out.push_str(&format!("  - {}\n", control_line(info).trim_start()));
    }
    out.push_str("加 automation_id，或者直接用 path 指定其中一个。");
    out
}

// ───────────────────────── UIA 包装 ─────────────────────────

fn capture(el: &UIElement, path: &[usize]) -> ElementInfo {
    let rect = el
        .get_bounding_rectangle()
        .map(|r| (r.get_left(), r.get_top(), r.get_right(), r.get_bottom()))
        .unwrap_or((0, 0, 0, 0));
    ElementInfo {
        path: path.to_vec(),
        title: el.get_name().unwrap_or_default(),
        control_type: el.get_control_type().ok(),
        automation_id: el.get_automation_id().unwrap_or_default(),
        class_name: el.get_classname().unwrap_or_default(),
        enabled: el.is_enabled().unwrap_or(false),
        offscreen: el.is_offscreen().unwrap_or(false),
        rect,
        pid: el.get_process_id().unwrap_or(0),
        hwnd: el.get_native_window_handle().ok().map(|h| h.to_string()),
    }
}

fn walker_or_fail(auto: &UIAutomation) -> Result<UITreeWalker, ToolFailure> {
    auto.get_control_view_walker().map_err(|e| {
        ToolFailure::failed(format!(
            "拿不到界面的控件树（{e}）。系统的 UI Automation 服务可能没起来；\
             重启一下 Kivai 再试。"
        ))
    })
}

/// 顶层窗口。按 walker 给的顺序（最上面的在前）；过滤掉没有标题、尺寸为 0 的。
pub fn list_windows(auto: &UIAutomation) -> Result<Vec<(UIElement, ElementInfo)>, ToolFailure> {
    let root = auto.get_root_element().map_err(|e| {
        ToolFailure::failed(format!(
            "读不到桌面根节点（{e}）。系统的 UI Automation 服务可能没起来。"
        ))
    })?;
    let walker = walker_or_fail(auto)?;
    let Some(children) = walker.get_children(&root) else {
        return Err(ToolFailure::failed(
            "桌面根节点下面一个窗口都读不到。可能是锁屏了，或者系统的界面服务没在跑。",
        ));
    };
    let mut out = Vec::new();
    for child in children {
        let info = capture(&child, &[]);
        if info.title.is_empty() {
            continue;
        }
        let (left, top, right, bottom) = info.rect;
        if right <= left || bottom <= top {
            continue;
        }
        out.push((child, info));
    }
    Ok(out)
}

pub fn lookup_window(
    auto: &UIAutomation,
    query: &WindowQuery,
) -> Result<Lookup<(UIElement, ElementInfo)>, ToolFailure> {
    let mut shown = Vec::new();
    let mut first: Option<(UIElement, ElementInfo)> = None;
    let mut count = 0usize;
    for (el, info) in list_windows(auto)? {
        if !query.matches(&info) {
            continue;
        }
        count += 1;
        if shown.len() < limits::CANDIDATES {
            shown.push(info.clone());
        }
        if first.is_none() {
            first = Some((el, info));
        }
    }
    if count == 0 {
        return Ok(Lookup::None);
    }
    if count == 1 {
        return Ok(match first {
            Some(one) => Lookup::One(one),
            // count == 1 却拿不到那一个：只可能是上面逻辑被改坏了。fail-closed。
            None => Lookup::None,
        });
    }
    Ok(Lookup::Many(shown))
}

pub fn find_window(
    auto: &UIAutomation,
    query: &WindowQuery,
) -> Result<(UIElement, ElementInfo), ToolFailure> {
    match lookup_window(auto, query)? {
        Lookup::One(one) => Ok(one),
        Lookup::None => Err(ToolFailure::failed(window_missing_text(query))),
        Lookup::Many(shown) => Err(ToolFailure::failed(many_windows_text(query, &shown))),
    }
}

/// 从窗口根开始，按 `path` 一段段往下走。走不到就是 `None`。
fn walk_path(
    walker: &UITreeWalker,
    window: &UIElement,
    path: &[usize],
) -> Option<(UIElement, ElementInfo)> {
    let mut current = window.clone();
    for index in path {
        let children = walker.get_children(&current)?;
        current = children.get(*index)?.clone();
    }
    let info = capture(&current, path);
    Some((current, info))
}

fn search_controls(
    walker: &UITreeWalker,
    parent: &UIElement,
    path: &[usize],
    depth: usize,
    query: &ControlQuery,
    cancel: &CancellationToken,
    visits: &mut usize,
    hits: &mut Vec<(UIElement, ElementInfo)>,
) -> Result<bool, ToolFailure> {
    if depth > limits::SEARCH_DEPTH {
        return Ok(false);
    }
    let Some(children) = walker.get_children(parent) else {
        return Ok(false);
    };
    for (index, child) in children.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed(INTERRUPTED));
        }
        if *visits >= limits::VISITS {
            return Ok(true);
        }
        *visits += 1;
        let mut child_path = path.to_vec();
        child_path.push(index);
        let info = capture(child, &child_path);
        if query.matches(&info) {
            hits.push((child.clone(), info));
            if hits.len() >= limits::CANDIDATES {
                // 已经确定「不止一个」了，不用继续找——候选只列前十个。
                return Ok(true);
            }
        }
        if search_controls(
            walker,
            child,
            &child_path,
            depth + 1,
            query,
            cancel,
            visits,
            hits,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn lookup_control(
    auto: &UIAutomation,
    window: &UIElement,
    query: &ControlQuery,
    cancel: &CancellationToken,
) -> Result<Lookup<(UIElement, ElementInfo)>, ToolFailure> {
    let walker = walker_or_fail(auto)?;

    if let Some(path) = &query.path {
        let Some((el, info)) = walk_path(&walker, window, path) else {
            return Ok(Lookup::None);
        };
        return Ok(if query.matches(&info) {
            Lookup::One((el, info))
        } else {
            Lookup::None
        });
    }

    let mut hits = Vec::new();
    let mut visits = 0usize;
    let limited = search_controls(
        &walker,
        window,
        &[],
        1,
        query,
        cancel,
        &mut visits,
        &mut hits,
    )?;
    if limited && visits >= limits::VISITS && hits.is_empty() {
        return Err(ToolFailure::failed(format!(
            "控件树太大，只检查了前 {} 个控件就停了，不能确定没有。\
             用 kivai_ui_controls 缩小范围，或者直接用 path 定位。",
            limits::VISITS
        )));
    }
    match hits.len() {
        0 => Ok(Lookup::None),
        1 => Ok(match hits.pop() {
            Some(one) => Lookup::One(one),
            None => Lookup::None,
        }),
        _ => Ok(Lookup::Many(hits.into_iter().map(|(_, info)| info).collect())),
    }
}

pub fn find_control(
    auto: &UIAutomation,
    window: &UIElement,
    window_title: &str,
    query: &ControlQuery,
    cancel: &CancellationToken,
) -> Result<(UIElement, ElementInfo), ToolFailure> {
    match lookup_control(auto, window, query, cancel)? {
        Lookup::One(one) => Ok(one),
        Lookup::None => Err(ToolFailure::failed(control_missing_text(
            query,
            window_title,
        ))),
        Lookup::Many(shown) => Err(ToolFailure::failed(many_controls_text(query, &shown))),
    }
}

/// 列控件树。过滤只影响「哪一行摆出来」，遍历和路径编号都不受影响。
pub struct TreeListing {
    pub nodes: Vec<ElementInfo>,
    pub truncated: bool,
    pub visit_limited: bool,
}

pub fn collect_tree(
    auto: &UIAutomation,
    window: &UIElement,
    depth: usize,
    filter: &ControlQuery,
    cancel: &CancellationToken,
) -> Result<TreeListing, ToolFailure> {
    let walker = walker_or_fail(auto)?;
    let mut listing = TreeListing {
        nodes: Vec::new(),
        truncated: false,
        visit_limited: false,
    };
    collect_children(
        &walker,
        window,
        &[],
        1,
        depth,
        filter,
        cancel,
        &mut listing,
        &mut 0usize,
    )?;
    Ok(listing)
}

#[allow(clippy::too_many_arguments)]
fn collect_children(
    walker: &UITreeWalker,
    parent: &UIElement,
    path: &[usize],
    depth: usize,
    max_depth: usize,
    filter: &ControlQuery,
    cancel: &CancellationToken,
    listing: &mut TreeListing,
    visits: &mut usize,
) -> Result<(), ToolFailure> {
    if depth > max_depth {
        return Ok(());
    }
    let Some(children) = walker.get_children(parent) else {
        return Ok(());
    };
    for (index, child) in children.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolFailure::failed(INTERRUPTED));
        }
        if listing.nodes.len() >= limits::NODES {
            listing.truncated = true;
            return Ok(());
        }
        if *visits >= limits::VISITS {
            listing.visit_limited = true;
            return Ok(());
        }
        *visits += 1;
        let mut child_path = path.to_vec();
        child_path.push(index);
        let info = capture(child, &child_path);
        if filter.matches(&info) {
            listing.nodes.push(info);
        }
        collect_children(
            walker,
            child,
            &child_path,
            depth + 1,
            max_depth,
            filter,
            cancel,
            listing,
            visits,
        )?;
    }
    Ok(())
}

/// 把一次 UIA 操作关进 blocking 线程，并加超时/取消。
///
/// 返回的是给模型看的文本；闭包里的所有 COM 指针都在这个函数返回前销毁。
pub async fn with_ui<F>(
    timeout: Duration,
    cancel: CancellationToken,
    f: F,
) -> Result<String, ToolFailure>
where
    F: FnOnce(&UIAutomation, &CancellationToken) -> Result<String, ToolFailure> + Send + 'static,
{
    with_ui_value(timeout, cancel, f).await
}

/// 同 [`with_ui`]，但闭包可以返回任意 `T`（截图要带一张图出来，不是文本）。
///
/// 拆成泛型的这一层，是因为超时/取消/线程异常这三条路径的文案只能有一份。
/// `with_ui` 自己只是 `T = String` 的特例。
pub async fn with_ui_value<T, F>(
    timeout: Duration,
    cancel: CancellationToken,
    f: F,
) -> Result<T, ToolFailure>
where
    T: Send + 'static,
    F: FnOnce(&UIAutomation, &CancellationToken) -> Result<T, ToolFailure> + Send + 'static,
{
    if cancel.is_cancelled() {
        return Err(ToolFailure::failed(INTERRUPTED));
    }
    let child = cancel.child_token();
    let inner = child.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let auto = UIAutomation::new().map_err(|e| {
            ToolFailure::failed(format!(
                "界面自动化没起来（{e}）。系统的 UI Automation 服务可能没在跑；\
                 重启一下 Kivai 再试。"
            ))
        })?;
        f(&auto, &inner)
    });

    tokio::select! {
        _ = cancel.cancelled() => {
            child.cancel();
            Err(ToolFailure::failed(INTERRUPTED))
        }
        joined = tokio::time::timeout(timeout, handle) => match joined {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(failure))) => Err(failure),
            Ok(Err(join_err)) => Err(ToolFailure::failed(format!(
                "界面操作线程异常结束（{join_err}）。这次操作可能没有完成；\
                 先用 kivai_ui_windows 看一眼现在的状态。"
            ))),
            Err(_) => {
                child.cancel();
                Err(ToolFailure::failed(format!(
                    "界面操作超过 {} 毫秒还没回来。目标应用可能没响应，或者正卡在系统弹窗上；\
                     Kivai 这边已经不等了，但系统里那次调用可能还在跑。别连续重试，\
                     先看一眼那个窗口。",
                    timeout.as_millis()
                )))
            }
        }
    }
}

/// 组装确认框。
///
/// `grant` 由动作决定：点击 / 设值 / 发按键给「本轮都允许操作这个窗口」，
/// `focus_window` 根本不走确认（`Act::gate` 直接放行），传 `None`。
/// 没有「总是允许」：窗口关掉之后同一个标题可能属于另一个进程，跨轮放行没有
/// 可靠的身份。
pub fn ask_of(summary: String, preview: String, grant: Option<RoundGrant>) -> Ask {
    Ask {
        summary,
        preview,
        existing: None,
        kind: AskKind::Ui,
        grant,
        persist: None,
        // 聚焦窗口不走这个函数（`Act::gate` 直接放行），所以到这里的一定是
        // 点击/设值/发按键。
        scope: Some(AutoScope::KivaiUi),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::confirm::GrantKey;

    fn info(
        title: &str,
        ty: ControlType,
        automation_id: &str,
        class_name: &str,
        path: Vec<usize>,
    ) -> ElementInfo {
        ElementInfo {
            path,
            title: title.to_string(),
            control_type: Some(ty),
            automation_id: automation_id.to_string(),
            class_name: class_name.to_string(),
            enabled: true,
            offscreen: false,
            rect: (0, 0, 100, 20),
            pid: 1234,
            hwnd: None,
        }
    }

    #[test]
    fn window_matching_is_exact_but_case_insensitive() {
        let q = WindowQuery {
            title: "记事本".into(),
            pid: None,
        };
        let mut w = info("记事本", ControlType::Window, "", "Notepad", vec![]);
        assert!(q.matches(&w));
        w.title = "无标题 - 记事本".into();
        assert!(!q.matches(&w), "不做 contains：多一个字都不行");
        w.title = "记事本".into();
        w.pid = 99;
        assert!(q.matches(&w));

        let by_pid = WindowQuery {
            title: "记事本".into(),
            pid: Some(99),
        };
        assert!(by_pid.matches(&w));
        w.pid = 1235;
        assert!(!by_pid.matches(&w), "给了 pid 就必须一起匹配");

        let ascii = WindowQuery {
            title: "Notepad".into(),
            pid: None,
        };
        w.title = "notepad".into();
        assert!(ascii.matches(&w), "大小写不敏感");
    }

    #[test]
    fn control_identity_needs_a_name_id_or_path() {
        let only_type = ControlQuery {
            name: None,
            control_type: Some(ControlType::Button),
            automation_id: None,
            class_name: None,
            path: None,
        };
        assert!(!only_type.is_identifying());
        assert!(!only_type.is_empty());

        for q in [
            ControlQuery {
                name: Some("保存".into()),
                control_type: None,
                automation_id: None,
                class_name: None,
                path: None,
            },
            ControlQuery {
                name: None,
                control_type: None,
                automation_id: Some("save".into()),
                class_name: None,
                path: None,
            },
            ControlQuery {
                name: None,
                control_type: None,
                automation_id: None,
                class_name: None,
                path: Some(vec![0, 2]),
            },
        ] {
            assert!(q.is_identifying());
        }
    }

    #[test]
    fn control_matching_is_exact_on_every_field() {
        let target = info("保存", ControlType::Button, "saveBtn", "Button", vec![0, 2, 1]);
        let q = ControlQuery {
            name: Some("保存".into()),
            control_type: Some(ControlType::Button),
            automation_id: Some("savebtn".into()),
            class_name: Some("button".into()),
            path: Some(vec![0, 2, 1]),
        };
        assert!(q.matches(&target), "所有字符串大小写不敏感");

        let mut near = target.clone();
        near.title = "保存并关闭".into();
        assert!(
            !ControlQuery {
                name: Some("保存".into()),
                control_type: None,
                automation_id: None,
                class_name: None,
                path: None,
            }
            .matches(&near),
            "名字不做前缀/包含匹配"
        );

        let mut other_path = target.clone();
        other_path.path = vec![0, 2, 2];
        assert!(
            !ControlQuery {
                name: None,
                control_type: None,
                automation_id: None,
                class_name: None,
                path: Some(vec![0, 2, 1]),
            }
            .matches(&other_path)
        );

        let mut wrong_type = target;
        wrong_type.control_type = Some(ControlType::MenuItem);
        assert!(
            !ControlQuery {
                name: None,
                control_type: Some(ControlType::Button),
                automation_id: None,
                class_name: None,
                path: None,
            }
            .matches(&wrong_type)
        );
    }

    #[test]
    fn control_type_names_round_trip() {
        for ty in [
            ControlType::Button,
            ControlType::CheckBox,
            ControlType::Edit,
            ControlType::MenuItem,
            ControlType::ListItem,
            ControlType::Window,
            ControlType::Pane,
            ControlType::AppBar,
        ] {
            let name = control_type_name(ty);
            assert_eq!(parse_control_type(name).unwrap(), ty);
            assert_eq!(parse_control_type(&name.to_lowercase()).unwrap(), ty);
        }
        let err = parse_control_type("buttonn").expect_err("拼错要失败");
        assert!(err.message().contains("Button"), "{}", err.message());
    }

    #[test]
    fn window_query_reads_title_and_pid_strictly() {
        let q = parse_window_query(&serde_json::json!({
            "window": "  记事本  ",
            "pid": 4321,
        }))
        .unwrap();
        assert_eq!(q.title, "  记事本  ", "标题不 trim：框里摆的就是匹配的那一份");
        assert_eq!(q.pid, Some(4321));

        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "window": "   " }),
            serde_json::json!({ "window": 7 }),
        ] {
            assert!(parse_window_query(&bad).is_err(), "{bad}");
        }
        for bad_pid in [
            serde_json::json!({ "window": "x", "pid": "12" }),
            serde_json::json!({ "window": "x", "pid": -1 }),
            serde_json::json!({ "window": "x", "pid": 0 }),
        ] {
            assert!(parse_window_query(&bad_pid).is_err(), "{bad_pid}");
        }
    }

    #[test]
    fn control_args_reject_an_unidentifiable_target() {
        let err = parse_control_arg(&serde_json::json!({
            "control": { "control_type": "Button" }
        }))
        .expect_err("只给类型不算定位");
        assert!(err.message().contains("至少要有"), "{}", err.message());

        let q = parse_control_arg(&serde_json::json!({
            "control": {
                "name": "搜索",
                "control_type": "edit",
                "automation_id": "search_box",
                "class_name": "Edit",
                "path": [0, 2, 1],
            }
        }))
        .unwrap()
        .expect("给了对象");
        assert_eq!(q.name.as_deref(), Some("搜索"));
        assert_eq!(q.control_type, Some(ControlType::Edit));
        assert_eq!(q.path, Some(vec![0, 2, 1]));
    }

    #[test]
    fn control_path_rejects_negative_or_empty_values() {
        for bad in [
            serde_json::json!({ "control": { "name": "x", "path": [] } }),
            serde_json::json!({ "control": { "name": "x", "path": [-1] } }),
            serde_json::json!({ "control": { "name": "x", "path": ["0"] } }),
        ] {
            assert!(parse_control_arg(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn timeout_and_depth_are_clamped() {
        let default = Duration::from_secs(9);
        let max = Duration::from_secs(30);
        assert_eq!(
            timeout_of(&serde_json::json!({}), default, max),
            default
        );
        assert_eq!(
            timeout_of(&serde_json::json!({ "timeout_ms": 0 }), default, max),
            default
        );
        assert_eq!(
            timeout_of(&serde_json::json!({ "timeout_ms": 60_000 }), default, max),
            max
        );
        assert_eq!(
            timeout_of(&serde_json::json!({ "timeout_ms": 1200 }), default, max),
            Duration::from_millis(1200)
        );

        assert_eq!(depth_of(&serde_json::json!({})), limits::DEPTH_DEFAULT);
        assert_eq!(depth_of(&serde_json::json!({ "depth": 0 })), limits::DEPTH_DEFAULT);
        assert_eq!(depth_of(&serde_json::json!({ "depth": 99 })), limits::DEPTH_MAX);
        assert_eq!(depth_of(&serde_json::json!({ "depth": 2 })), 2);
    }

    #[test]
    fn rendering_quotes_names_and_says_when_it_truncated() {
        let mut w = info("记事本\n第二行", ControlType::Window, "", "Notepad", vec![]);
        w.pid = 4321;
        w.hwnd = Some("Handle(0xABC)".into());
        let windows = render_windows(&[w.clone()]);
        assert!(windows.contains("title=\"记事本\\n第二行\""), "{windows}");
        assert!(windows.contains("pid=4321"), "{windows}");

        let mut edit = info("搜索", ControlType::Edit, "search_box", "Edit", vec![0, 2]);
        edit.offscreen = true;
        let filter = ControlQuery {
            name: Some("搜索".into()),
            control_type: None,
            automation_id: None,
            class_name: None,
            path: None,
        };
        let text = render_controls(&w, &[edit], 3, false, false, &filter);
        assert!(text.contains("name=\"搜索\""), "{text}");
        assert!(text.contains("[0,2]"), "{text}");
        assert!(text.contains("offscreen"), "{text}");
        assert!(text.contains("共列出 1 个控件"), "{text}");

        let truncated = render_controls(&w, &[], 3, true, true, &filter);
        assert!(truncated.contains("达到上限"), "{truncated}");
        assert!(truncated.contains("遍历到上限"), "{truncated}");
        assert!(truncated.contains("没有匹配的控件"), "{truncated}");
    }

    #[test]
    fn missing_targets_tell_the_model_to_list_first() {
        let q = WindowQuery {
            title: "微信".into(),
            pid: None,
        };
        let text = window_missing_text(&q);
        assert!(text.contains("kivai_ui_windows"), "{text}");
        assert!(text.contains("逐字一致"), "{text}");

        let cq = ControlQuery {
            name: Some("发送".into()),
            control_type: Some(ControlType::Button),
            automation_id: None,
            class_name: None,
            path: None,
        };
        let text = control_missing_text(&cq, "微信");
        assert!(text.contains("kivai_ui_controls"), "{text}");
        assert!(!text.contains("path="), "没给 path 就不该提 path：{text}");
    }

    #[test]
    fn ask_never_remembers_and_only_grants_what_it_was_given() {
        let ask = ask_of("summary".into(), "preview".into(), None);
        assert_eq!(ask.kind, AskKind::Ui);
        assert!(ask.grant.is_none(), "focus_window 不给本轮放行（它根本不问）");
        assert!(ask.persist.is_none());
        assert!(ask.existing.is_none());

        let ask = ask_of(
            "summary".into(),
            "preview".into(),
            Some(RoundGrant {
                key: GrantKey::Scope("ui:x".into()),
                label: "本轮都允许操作这个窗口",
            }),
        );
        assert!(ask.grant.is_some(), "点击要给本轮放行");
        assert!(ask.persist.is_none(), "界面动作永远不给跨轮放行");
    }

    /// 真桌面上把只读那条路走一遍：COM 起得来、根节点拿得到、至少列出一个窗口。
    ///
    /// 默认不跑：没有交互式桌面的会话（服务、CI）里 UIA 根本连不上桌面，失败没有意义。
    /// 手动跑：`cargo test --lib -- --ignored ui_smoke`
    #[tokio::test]
    #[ignore = "要真实的交互式桌面"]
    async fn ui_smoke_lists_the_current_desktop() {
        let text = with_ui(limits::LIST_TIMEOUT, CancellationToken::new(), |auto, _| {
            let items = list_windows(auto)?;
            let rendered: Vec<ElementInfo> = items.into_iter().map(|(_, info)| info).collect();
            Ok(render_windows(&rendered))
        })
        .await
        .expect("在真实桌面上列窗口不应该失败");

        assert!(text.contains("顶层窗口"), "{text}");
        assert!(!text.contains("顶层窗口 0 个"), "一个窗口都没列到：{text}");
    }
}
