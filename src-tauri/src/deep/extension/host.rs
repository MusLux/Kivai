//! 工具窗口的宿主、自定义协议和扩展管理器命令。
//!
//! ## 两层壳
//!
//! 工具窗口里先加载**宿主页**（`extension-host.html`，属于 Kivai 自己），宿主页
//! 再套一个 `sandbox` iframe 加载扩展的 `ui/`。两层各有各的责任：
//!
//! - 宿主页：画标题栏、转发 bridge、显示确认框、调用 Tauri 命令；
//! - iframe：只跑扩展的 HTML/CSS/JS，拿不到 Tauri IPC，也发不出网络请求。
//!
//! 扩展代码不能直接 `invoke`：Tauri 的初始化脚本只注入主 frame。iframe 里唯一的
//! 出口是 `window.kivai`，这个对象由 [`bridge_script`] 注入，消息交给宿主页，
//! 宿主页再按白名单调命令。所以「扩展没有 Tauri IPC」不是靠约定，是结构上成立的。
//!
//! ## 自定义协议只暴露 `ui/`
//!
//! `kivai-ext` 协议只服务当前窗口对应的那个包的 `ui/` 目录：路径先做百分号解码，
//! 再逐段拒绝 `..`、`\`、NUL，最后 canonicalize 一次并确认仍在 `ui/` 之内。
//! 扩展 id 必须和窗口登记的那一个一致——一个扩展的 iframe 不能借协议去读另一个
//! 扩展的文件。
//!
//! ## UI 动作也要确认
//!
//! `kivai.action()` / `kivai.native()` / `kivai.run()` 都不是后门：三种调用先把
//! 参数包成和清单动作等价的临时动作，再问工具自己的 `gate`，需要确认时生成和
//! 模型调用时同一份 [`Ask`](crate::tools::confirm::Ask)，由宿主页摆给用户看，
//! 用户点允许之后才执行。能力判据、工作目录、路径边界、命令白名单、输出上限
//! 全部由被转发的原生工具负责——这里只做一次"要不要问"。
//!
//! 待确认的那次调用按 token 单次有效，绑定发起它的宿主（窗口或内嵌进程），
//! 超过 [`UI_PENDING_TTL`] 自动作废。UI 路径**不**咨询 P1 的确认策略，也**不**
//! 发本轮授权：策略只处理模型发起的确认。

use super::action::ExtensionAction;
use super::appearance;
use super::discovery::ExtensionPackage;
use super::manifest::Capability;
use super::manifest::{
    self, ActionSpec, Expose, ExtensionKind, RunMode, UiHost, UiMode, UiSpec, MAX_RUN_ARGS,
};
use super::{runtime, store, titlebar_default, ExtError};
use crate::tools::confirm::Gate;
use base64::Engine as _;
use crate::deep::gate::{self, Access};
use crate::deep::paths::display;
use crate::deep::project;
use crate::error::{fail, Result};
use crate::state::AppState;
use crate::tools::{ImageSink, Tool, ToolCtx, ToolFailure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::http::{Response, StatusCode, header};
use tauri::{
    AppHandle, Emitter, Manager, Runtime, State, UriSchemeContext, Webview, WebviewWindow,
    WebviewWindowBuilder, WebviewUrl,
};
use tokio_util::sync::CancellationToken;

/// 确认策略变了（授权 / 收回 / 暂停 / 插件开关）。界面收到后重读徽标状态。
pub const POLICY_CHANGED_EVENT: &str = "extension-policy-changed";

/// 自定义协议的 scheme。
pub const SCHEME: &str = "kivai-ext";
/// 窗口 label 的前缀。主窗口是 `main`，扩展窗口是 `ext-<id>`。
pub const LABEL_PREFIX: &str = "ext-";
/// 主窗口的 label。内嵌进程只属于它。
pub const MAIN_LABEL: &str = "main";
/// 内嵌进程 id 的前缀。合法扩展 id 里不可能有 `-`，协议层能一眼区分。
pub const PROCESS_PREFIX: &str = "proc-";
/// 宿主登记发生变化（打开/关闭/被 close_all 收走）时通知主窗口。
pub const HOSTS_CHANGED: &str = "extension-hosts-changed";
/// 一个 UI 文件的上限。扩展包是本地文件，但协议读文件前仍然要先看大小。
const MAX_UI_FILE: u64 = 32 * 1024 * 1024;
/// 管理器图标的上限。图标会以 data URL 随列表下发，太大就不读，界面用默认图标。
const MAX_ICON_FILE: u64 = 256 * 1024;
/// 待确认的 UI 动作多久作废。
const UI_PENDING_TTL: Duration = Duration::from_secs(5 * 60);
/// 窗口标题上限（字符数）。
const MAX_TITLE_CHARS: usize = 120;
/// 扩展 UI 在 Windows 上的 origin；自定义协议在 Windows 上走
/// `http://<scheme>.localhost`。其他平台走 `<scheme>://localhost`。
#[cfg(windows)]
const EXT_ORIGIN: &str = "http://kivai-ext.localhost";
#[cfg(not(windows))]
const EXT_ORIGIN: &str = "kivai-ext://localhost";

/// 一个打开着的工具 UI 宿主。两种形态互斥：`Window` 有系统窗口，
/// `Embedded` 只在主窗口里有一个 iframe 进程。
#[derive(Debug)]
pub struct HostWindow {
    /// 逻辑 label，仍是 `ext-<id>`。内嵌宿主没有同名原生窗口。
    pub label: String,
    pub session_id: String,
    pub extension_id: String,
    /// 打开窗口时校验通过的那份包。清单被改之后要重开窗口才生效。
    /// 界面文件固定从 `<包>/ui/` 服务，内置包也一样。
    pub package: Arc<ExtensionPackage>,
    /// 相对包内 `ui/` 的入口文件（`ui/index.html` → `index.html`）。
    pub entry: String,
    pub host: UiHost,
    /// 只有内嵌宿主有：`proc-<uuid>`，同时是协议路径里的能力凭据。
    pub process_id: Option<String>,
    /// 原生窗口是自己（`ext-<id>`）；内嵌进程是 `main`。
    pub owner_label: String,
    /// 扩展自己改过的标题。原生窗口只用于重开时回读；内嵌进程用它同步侧栏。
    pub title: Mutex<String>,
    /// 打开时间（毫秒），进程列表按它倒序。
    pub opened_ms: i64,
}

impl HostWindow {
    /// 确认 token 绑定的宿主 key：内嵌用 processId，原生用 label。
    pub fn key(&self) -> &str {
        self.process_id.as_deref().unwrap_or(&self.label)
    }

    /// 这个窗口里画什么。缺 `ui` 的插件不会走到这里，按 `Html` 兜底。
    pub fn ui_mode(&self) -> UiMode {
        self.package
            .manifest
            .ui
            .as_ref()
            .map(|ui| ui.mode)
            .unwrap_or(UiMode::Html)
    }

    /// 是不是「Kivai 自己画的终端」。这个判断只决定渲染路径，不授予任何能力。
    pub fn is_terminal(&self) -> bool {
        self.ui_mode() == UiMode::Terminal
    }

    /// 是不是「Kivai 自己画的浏览器」。和终端同构，只决定渲染路径。
    pub fn is_browser(&self) -> bool {
        self.ui_mode() == UiMode::Browser
    }

    pub fn entry_url(&self) -> String {
        // 终端 / 浏览器由 Kivai 自己渲染，没有包内页面可服务。给空串而不是一个
        // 会 404 的地址：前端按 `mode` 分支，走到这一行只说明有人漏判了。
        if self.ui_mode().is_host_drawn() {
            return String::new();
        }
        match self.host {
            UiHost::Window => format!(
                "{}/{}/{}",
                EXT_ORIGIN,
                self.extension_id,
                encode_path(&self.entry)
            ),
            UiHost::Embedded => format!(
                "{}/{}/{}/{}",
                EXT_ORIGIN,
                self.process_id.as_deref().unwrap_or(""),
                self.extension_id,
                encode_path(&self.entry)
            ),
        }
    }
}

#[derive(Default)]
struct RegistryInner {
    by_label: HashMap<String, Arc<HostWindow>>,
    /// 内嵌进程 id → label。原生宿主不在这里。
    by_process: HashMap<String, String>,
    /// `close_all` 每清一次 +1。打开命令用它卡住「检查完又插回已关闭世界」的竞态。
    generation: u64,
}

/// 打开着的宿主。原生窗口按 label 索引，内嵌进程另有一张 processId 索引。
#[derive(Clone, Default)]
pub struct HostRegistry {
    inner: Arc<RwLock<RegistryInner>>,
}

impl HostRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn insert_locked(inner: &mut RegistryInner, host: Arc<HostWindow>) {
        if let Some(old) = inner.by_label.remove(&host.label)
            && let Some(pid) = &old.process_id
        {
            inner.by_process.remove(pid);
        }
        if let Some(pid) = &host.process_id {
            inner.by_process.insert(pid.clone(), host.label.clone());
        }
        inner.by_label.insert(host.label.clone(), host);
    }

    /// 只在 `close_all` 之后没有发生过 drain 时插入。同一 label 已经存在时
    /// 返回已有的那个（并发打开只产生一个宿主）。
    pub fn insert_if_current(
        &self,
        host: Arc<HostWindow>,
        generation: u64,
    ) -> Result<Arc<HostWindow>> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| crate::error::KivaiError::Msg("扩展宿主表不可用。".into()))?;
        if inner.generation != generation {
            return fail("扩展上下文已切换，请重试。");
        }
        if let Some(existing) = inner.by_label.get(&host.label).cloned() {
            if existing.host != host.host {
                return fail(mode_mismatch_message());
            }
            return Ok(existing);
        }
        Self::insert_locked(&mut inner, host.clone());
        Ok(host)
    }

    pub fn generation(&self) -> u64 {
        match self.inner.read() {
            Ok(inner) => inner.generation,
            Err(_) => 0,
        }
    }

    /// 只有 `Window` 形态的宿主。协议层和窗口命令都用它，主窗口进来永远拿不到。
    pub fn get_native(&self, label: &str) -> Option<Arc<HostWindow>> {
        match self.inner.read() {
            Ok(inner) => inner
                .by_label
                .get(label)
                .filter(|host| host.host == UiHost::Window)
                .cloned(),
            Err(_) => None,
        }
    }

    /// 只有 `Embedded` 形态的宿主。
    pub fn get_embedded(&self, process_id: &str) -> Option<Arc<HostWindow>> {
        match self.inner.read() {
            Ok(inner) => inner
                .by_process
                .get(process_id)
                .and_then(|label| inner.by_label.get(label))
                .filter(|host| host.host == UiHost::Embedded)
                .cloned(),
            Err(_) => None,
        }
    }

    /// 同一个扩展最多一个宿主，两种形态在这里合并查找。
    pub fn find_by_extension(&self, extension_id: &str) -> Option<Arc<HostWindow>> {
        match self.inner.read() {
            Ok(inner) => inner
                .by_label
                .values()
                .find(|host| host.extension_id == extension_id)
                .cloned(),
            Err(_) => None,
        }
    }

    pub fn list_embedded(&self, owner_label: &str) -> Vec<Arc<HostWindow>> {
        let mut hosts: Vec<_> = match self.inner.read() {
            Ok(inner) => inner
                .by_label
                .values()
                .filter(|host| {
                    host.host == UiHost::Embedded && host.owner_label == owner_label
                })
                .cloned()
                .collect(),
            Err(_) => Vec::new(),
        };
        hosts.sort_by(|a, b| b.opened_ms.cmp(&a.opened_ms));
        hosts
    }

    pub fn remove_native(&self, label: &str) -> Option<Arc<HostWindow>> {
        let mut inner = self.inner.write().ok()?;
        if inner
            .by_label
            .get(label)
            .map(|host| host.host != UiHost::Window)
            .unwrap_or(true)
        {
            return None;
        }
        let host = inner.by_label.remove(label)?;
        if let Some(pid) = &host.process_id {
            inner.by_process.remove(pid);
        }
        Some(host)
    }

    pub fn remove_embedded(&self, process_id: &str) -> Option<Arc<HostWindow>> {
        let mut inner = self.inner.write().ok()?;
        let label = inner.by_process.get(process_id)?.clone();
        let host = inner.by_label.remove(&label)?;
        inner.by_process.remove(process_id);
        Some(host)
    }

    pub fn remove_by_extension(&self, extension_id: &str) -> Vec<Arc<HostWindow>> {
        let Ok(mut inner) = self.inner.write() else {
            return Vec::new();
        };
        let labels: Vec<String> = inner
            .by_label
            .iter()
            .filter(|(_, host)| host.extension_id == extension_id)
            .map(|(label, _)| label.clone())
            .collect();
        let mut removed = Vec::with_capacity(labels.len());
        for label in labels {
            if let Some(host) = inner.by_label.remove(&label) {
                if let Some(pid) = &host.process_id {
                    inner.by_process.remove(pid);
                }
                removed.push(host);
            }
        }
        removed
    }

    /// 清空所有宿主。generation 跟着 +1：在 drain 之前通过检查的打开命令
    /// 不能把新宿主插回这个已经关闭的世界。
    pub fn drain(&self) -> Vec<Arc<HostWindow>> {
        match self.inner.write() {
            Ok(mut inner) => {
                inner.generation = inner.generation.wrapping_add(1);
                inner.by_process.clear();
                inner.by_label.drain().map(|(_, v)| v).collect()
            }
            Err(_) => Vec::new(),
        }
    }
}

fn mode_mismatch_message() -> String {
    "EXT_HOST_MODE_MISMATCH：这个工具已经以另一种窗口形态打开，先关掉它再切换。".into()
}

/// 等用户点「允许」的一次 UI 调用：三种入口共用一个 token 表。
#[derive(Debug)]
pub enum PendingKind {
    /// 清单里的动作（`kivai.action`）。
    Extension { action: ActionSpec, input: Value },
    /// 转发给原生工具（`kivai.native`）。参数已经是最终值。
    Native { tool: String, args: Value },
    /// 运行程序（`kivai.run`）。参数和选项已经是最终值。
    Run {
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        mode: RunMode,
    },
}

/// 等用户点「允许」的一次 UI 调用。
#[derive(Debug)]
pub struct PendingUiAction {
    /// 绑定 `HostWindow::key()`：原生窗口用 label，内嵌进程用 processId。
    pub host_key: String,
    pub session_id: String,
    pub extension_id: String,
    pub package: Arc<ExtensionPackage>,
    pub kind: PendingKind,
    pub created_ms: u128,
}

/// UI 动作待确认表。token 单次有效。
#[derive(Clone, Default)]
pub struct PendingRegistry {
    inner: Arc<Mutex<HashMap<String, PendingUiAction>>>,
}

impl PendingRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, pending: PendingUiAction) -> Option<String> {
        let token = crate::db::new_id();
        let mut map = self.inner.lock().ok()?;
        purge_locked(&mut map);
        map.insert(token.clone(), pending);
        Some(token)
    }

    /// 校验宿主之后才消费 token。先取走再比对的话，错误窗口的一次调用就能
    /// 把合法窗口的 token 吃掉，用户点「允许」时只会看到「已过期」。
    pub fn take_for(&self, token: &str, expected_host: &str) -> Option<PendingUiAction> {
        let mut map = self.inner.lock().ok()?;
        purge_locked(&mut map);
        if map
            .get(token)
            .map(|pending| pending.host_key != expected_host)
            .unwrap_or(true)
        {
            return None;
        }
        map.remove(token)
    }

    /// 窗口/进程关掉之后，它没点完的确认一并作废——否则 token 会留到超时，
    /// 而那个宿主已经不存在了。
    pub fn clear_host(&self, host_key: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.retain(|_, p| p.host_key != host_key);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut map) = self.inner.lock() {
            map.clear();
        }
    }
}

fn purge_locked(map: &mut HashMap<String, PendingUiAction>) {
    let now = now_ms();
    map.retain(|_, p| !expired_at(p.created_ms, now));
}

fn expired_at(created_ms: u128, now_ms: u128) -> bool {
    now_ms.saturating_sub(created_ms) > UI_PENDING_TTL.as_millis()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// 给宿主页和会话用的窗口信息。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionWindowInfo {
    pub extension_id: String,
    pub name: String,
    pub title: String,
    pub entry_url: String,
    pub icon: Option<String>,
    pub window_label: String,
    /// 这个包声明的公开能力。宿主页据此决定放哪些桥方法；后端仍会再验一次。
    pub capabilities: Vec<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionList {
    /// 深度AI 总开关。**这是唯一决定扩展可不可见的判据。**
    pub enabled: bool,
    /// 扩展包已经读进来了（等价于开关开着）。工作目录没设/打不开时仍然是
    /// `true`——不能因为没选目录就把整个扩展功能藏起来。
    pub ready: bool,
    /// 门禁是否 `Ready`（开关开着 + 工作目录可用）。只决定**动作**能不能执行：
    /// 打开工具、跑扩展动作、写文件这些都还要过它；列表本身照常展示。
    pub workspace_ready: bool,
    pub packages: Vec<ExtensionInfo>,
    /// 工具模块和插件模块。两套互不相通，按 `kind` 分。
    pub modules: Vec<ExtensionModuleInfo>,
    /// 「自建工具/自建插件」二级层级的顺序。条目可以是模块，也可以是直接放在
    /// 分类下的工具/插件；开元分类固定，不在这里。
    pub level2: Vec<Level2OrderInfo>,
    pub errors: Vec<String>,
    pub shadowed: Vec<String>,
    /// 关联了但没生效的外部包（目录没了、清单坏了、或被更高优先级的同 id 包覆盖）。
    /// 它们不在 `packages` 里，但管理器要能看到并移除这条关联。
    pub inactive_links: Vec<InactiveLinkInfo>,
}

impl ExtensionList {
    fn inactive(enabled: bool) -> Self {
        Self {
            enabled,
            ready: false,
            workspace_ready: false,
            packages: Vec::new(),
            modules: Vec::new(),
            level2: Vec::new(),
            errors: Vec::new(),
            shadowed: Vec::new(),
            inactive_links: Vec::new(),
        }
    }
}

/// 管理器里的一个模块。`built_in` 的模块不能改名/删除；`is_default` 的
/// 「未分类」模块不画出来，它的成员就是直接挂在分类下的工具/插件。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionModuleInfo {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub built_in: bool,
    /// 固定模块（当前只有「MCP（自建）」）：界面不能改名/删除/手动添加入口，
    /// 里面的卡片也不能拖出去。只影响界面归属，不参与运行时权限判据。
    pub locked: bool,
    pub is_default: bool,
    /// 模块里卡片的显示顺序。只由 `list_extensions` 按发现顺序 + 保存过的
    /// 排序算好填进来；其它接口返回的模块对象里是空数组。
    pub members: Vec<String>,
}

impl From<store::ExtensionModule> for ExtensionModuleInfo {
    fn from(m: store::ExtensionModule) -> Self {
        let is_default = store::is_default_module_id(&m.id);
        Self {
            id: m.id,
            kind: if m.kind == "tool" { "tool" } else { "plugin" },
            name: m.name,
            built_in: m.built_in,
            locked: m.locked,
            is_default,
            members: Vec::new(),
        }
    }
}

/// 二级层级上的一个条目。`entry_kind` 是 `module` 或 `extension`。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Level2EntryRef {
    pub entry_kind: String,
    pub id: String,
}

impl From<store::Level2Entry> for Level2EntryRef {
    fn from(e: store::Level2Entry) -> Self {
        Self {
            entry_kind: e.entry_kind,
            id: e.id,
        }
    }
}

impl From<Level2EntryRef> for store::Level2Entry {
    fn from(e: Level2EntryRef) -> Self {
        Self {
            entry_kind: e.entry_kind,
            id: e.id,
        }
    }
}

/// 一套（工具/插件）的二级层级顺序。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Level2OrderInfo {
    pub kind: &'static str,
    pub entries: Vec<Level2EntryRef>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InactiveLinkInfo {
    pub extension_id: String,
    pub kind: String,
    pub path: String,
    /// 为什么没生效（给人看的一句话）。
    pub reason: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionInfo {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub version: String,
    pub description: String,
    /// 所属模块的 id（多对多）。名字/内置标记在 `ExtensionList.modules` 里。
    pub module_ids: Vec<String>,
    /// 清单里声明的图标路径。空字符串/`null` 都表示没有图标文件。
    pub icon: Option<String>,
    /// 管理器直接能用的图标（data URL）。读不到、越界或太大时为 `null`，
    /// 前端回退默认图标；它不参与门禁，也不代表包本身失效。
    pub icon_data_url: Option<String>,
    pub scope: &'static str,
    pub built_in: bool,
    /// 插件开关；工具恒为 `true`。
    pub enabled: bool,
    /// 从管理器「关联」进来的外部包。只有这种包能在这里移除。
    pub linked: bool,
    pub window_open: bool,
    /// 这个工具已经在标题栏里（显式引用，或作为模块成员自动显示）。
    pub in_titlebar: bool,
    pub path: String,
    /// 清单声明的公开能力（`mcp.manage` / `policy.auto_approve` 等）。内置包和
    /// 用户包同表；`mcp.connect` 已废弃，仍可能出现但不再影响行为。
    pub capabilities: Vec<&'static str>,
    /// 这个包实际请求的能力：声明 ∪ 动作推断。授权框/管理器按它展示。
    pub requested_capabilities: Vec<&'static str>,
    /// 能力授权状态。管理器卡片徽标和详情都用它；待授权时打开/启用会先弹授权框。
    pub capability: super::capability::CapabilityDetail,
    /// 确认策略插件的状态；不是策略插件时为 `None`。管理器据此画徽标、
    /// 决定「打开开关」要不要先弹授权框。
    pub policy: Option<super::policy::PolicySummary>,
    /// 本地 MCP 插件声明的服务器；不是 MCP 插件时为 `None`。
    pub mcp: Option<McpInfo>,
    pub ui: Option<UiInfo>,
    pub actions: Vec<ActionInfo>,
}

/// 管理器展示一张本地 MCP 插件卡需要的全部信息。
///
/// `command` / `args` 是**明摆给用户看**的：装包和首次启用时都要让用户知道
/// 点开开关会启动什么。`env_names` 只给键名，值可能含密钥，不往界面送。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInfo {
    pub command: String,
    pub args: Vec<String>,
    pub env_names: Vec<String>,
    /// 清单里这份命令的哈希；首次启用确认记录的就是它。
    pub command_hash: String,
    /// 当前这份命令 + 这个目录已经确认过。内置包恒为 `true`。
    pub approved: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiInfo {
    /// `html` / `terminal`。管理器据此决定双击后画什么。
    pub mode: &'static str,
    /// `window` / `embedded`。管理器据此显示形态和双击行为。
    pub host: &'static str,
    pub title: String,
    pub entry: String,
    pub width: u32,
    pub height: u32,
    pub min_width: u32,
    pub min_height: u32,
}

/// 一个正在主窗口里运行的内嵌工具进程。只存在于本次应用运行期。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedProcessInfo {
    pub process_id: String,
    pub extension_id: String,
    pub name: String,
    pub title: String,
    /// `html`（包内页面）或 `terminal`（Kivai 自己画的终端）。
    pub mode: &'static str,
    pub entry_url: String,
    pub icon_data_url: Option<String>,
    pub session_id: String,
    pub capabilities: Vec<&'static str>,
    pub opened_ms: i64,
}

/// 统一打开入口的结果：后端按清单里的 `ui.host` 决定开哪种宿主。
#[derive(Serialize, Debug)]
#[serde(tag = "host", rename_all = "lowercase")]
pub enum OpenToolResult {
    Window { info: ExtensionWindowInfo },
    Embedded { process: EmbeddedProcessInfo },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionInfo {
    pub id: String,
    pub title: String,
    pub description: String,
    pub expose: &'static str,
    pub requires_window: bool,
    pub needs_confirmation: bool,
    pub kind: &'static str,
    /// 第 3 层：这个动作现在给不给模型。能进模型的动作默认 `true`；
    /// `expose: "ui"` 的动作恒为 `false`，界面也不会画开关。
    pub model_enabled: bool,
}

/// UI 调一次动作的结果。`confirm` 时带 token，用户点允许后走
/// [`extension_ui_confirm`]。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCallResult {
    /// `done` / `confirm` / `denied`
    pub status: &'static str,
    pub token: Option<String>,
    pub message: Option<String>,
    pub summary: Option<String>,
    pub preview: Option<String>,
    pub existing: Option<String>,
    /// 截图/读图一类动作带回的图片，直接进 iframe，不进对话历史。
    pub images: Vec<UiImage>,
}

/// UI 调用带回的一张图：data URL 形式，sandbox iframe 里可以直接当 `src`。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiImage {
    pub mime: String,
    pub data_url: String,
}

impl UiCallResult {
    fn done_with(message: String, images: Vec<UiImage>) -> Self {
        Self {
            status: "done",
            token: None,
            message: Some(message),
            summary: None,
            preview: None,
            existing: None,
            images,
        }
    }

    fn denied(message: impl Into<String>) -> Self {
        Self {
            status: "denied",
            token: None,
            message: Some(message.into()),
            summary: None,
            preview: None,
            existing: None,
            images: Vec::new(),
        }
    }
}

// ─────────────────────────── 管理器命令 ───────────────────────────

/// 管理器/窗口命令共用的一次加载结果。
pub(crate) struct LoadedContext {
    pub(crate) access: Access,
    pub(crate) packages: Vec<Arc<ExtensionPackage>>,
    pub(crate) errors: Vec<ExtError>,
    pub(crate) shadowed: Vec<String>,
    pub(crate) enabled_plugins: HashSet<String>,
    /// 管理器关联表里的扩展 id（只记路径，不复制文件）。
    pub(crate) linked_ids: HashSet<String>,
    /// 每个扩展所属的模块 id（由模块成员表和默认「未分类」桶决定）。
    pub(crate) links: HashMap<String, Vec<String>>,
}

pub(crate) fn access_and_packages(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<LoadedContext> {
    let mut ctx = state.with_db(|conn| {
        let access = gate::check(conn, session_id)?;
        // 扩展是全局的：扫描只看全局扩展目录、安装目录和关联包，**和工作目录/
        // 项目无关**。工作目录只在动作执行时当数据边界。
        let project_root = match (&access, session_id) {
            (Access::Ready(_), Some(sid)) => {
                project::dir_for_session(conn, sid)?.map(PathBuf::from)
            }
            _ => None,
        };
        let extensions_root = state.extensions_root();
        // 旧版本把包写在工作目录/项目目录里；第一次在这个目录上打开管理器时
        // 把它们复制进全局扩展目录，包就不会因为换了目录而消失。
        let mut legacy_roots = Vec::new();
        if let Some(ws) = access.workspace() {
            legacy_roots.push(ws.root().to_path_buf());
        }
        if let Some(root) = &project_root {
            legacy_roots.push(root.clone());
        }
        for note in runtime::migrate_workspace_packages(conn, &extensions_root, &legacy_roots) {
            eprintln!("[扩展] {note}");
        }
        let loaded = runtime::load(
            conn,
            Some(&extensions_root),
            &state.extension_windows,
            &state.http,
        )?;
        let mut links = HashMap::new();
        for package in &loaded.discovery.packages {
            links.insert(
                package.id().to_string(),
                store::module_ids_of(conn, package.id()).unwrap_or_default(),
            );
        }
        let linked_ids = store::linked_list(conn)?
            .into_iter()
            .map(|link| link.extension_id)
            .collect();
        Ok(LoadedContext {
            access,
            packages: loaded.discovery.packages.clone(),
            errors: loaded.discovery.errors.clone(),
            shadowed: loaded.discovery.shadowed.clone(),
            enabled_plugins: loaded.enabled_plugins,
            linked_ids,
            links,
        })
    })?;

    // 策略插件「开着、却没有有效授权」不该存在：授权已经什么都不放行了，开关
    // 还亮着只会让管理器显示成「开 + 待授权」。收回授权、仅本次运行的授权在
    // 重启时被清掉、清单改过，都会走到这里，统一把开关落成关。重新生效的唯一
    // 入口是授权框——`policy::extension_policy_approve` 在保存授权时会把开关
    // 一起打开。只有 `Off`（项目会话 + 深度AI 关着）不动库：那一档扩展根本不
    // 生效，不该因为切了个会话就改用户的开关。工作目录没设时扩展仍然可用，
    // 所以策略照常处理。
    if !matches!(ctx.access, Access::Off) {
        let mut enabled = ctx.enabled_plugins.clone();
        state.with_db(|conn| {
            super::policy::disable_without_grant(conn, &ctx.packages, &mut enabled)
        })?;
        ctx.enabled_plugins = enabled;
    }

    // 重算确认策略。放在这里而不是每个调用方：任何一次「重新读扩展」都必须让
    // 生效范围跟着变——否则关掉插件、改完清单之后，旧的免确认还在生效。
    //
    // 只有 `Off` 时清空：那一档没有动作能跑。没有工作目录不等于没动作——
    // 不碰文件的那部分照常执行，策略跟着它们走。
    state.with_db(|conn| {
        if !matches!(ctx.access, Access::Off) {
            state
                .extension_policy
                .refresh(conn, &ctx.packages, &ctx.enabled_plugins);
        } else {
            state.extension_policy.clear();
        }
        Ok(())
    })?;
    Ok(ctx)
}

/// 模块当前成员按发现顺序（`packages` 的顺序）排出来的自然顺序。
///
/// 面板一直按发现顺序显示模块成员；用户手动排过序之后，保存的顺序叠在它
/// 上面（见 `store::module_member_order`）。
fn natural_module_members(
    conn: &rusqlite::Connection,
    packages: &[Arc<ExtensionPackage>],
    module_id: &str,
) -> Result<Vec<String>> {
    let members: HashSet<String> = store::module_members(conn, module_id)?.into_iter().collect();
    Ok(packages
        .iter()
        .map(|p| p.id().to_string())
        .filter(|id| members.contains(id))
        .collect())
}

/// 把模块里的一个成员插到顺序的第 `index` 位并保存。
fn reorder_module_member(
    conn: &rusqlite::Connection,
    packages: &[Arc<ExtensionPackage>],
    module_id: &str,
    extension_id: &str,
    index: usize,
) -> Result<()> {
    let natural = natural_module_members(conn, packages, module_id)?;
    let mut order = store::module_member_order(conn, module_id, &natural)?;
    order.retain(|id| id != extension_id);
    let at = index.min(order.len());
    order.insert(at, extension_id.to_string());
    store::module_member_order_save(conn, module_id, &natural, &order)?;
    Ok(())
}

/// 管理器列表。
///
/// **扩展看不看得见只由深度AI 开关决定**：开关开着就列包，哪怕工作目录没设/
/// 打不开。扩展是全局的，不跟工作目录/项目走；工作目录只在动作层过门禁——
/// 列表里的 `workspaceReady` 告诉界面那些动作现在能不能执行。
#[tauri::command]
pub async fn list_extensions(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<ExtensionList> {
    let enabled = state.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
    if !enabled {
        return Ok(ExtensionList::inactive(false));
    }
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    // 标题栏里只有显式工具引用。「在标题栏」不再看模块成员——标题栏的模块
    // 是添加时从扩展模块拷出来的一份独立引用，改哪边都不回写另一边。
    let (in_titlebar, modules, level2) = state.with_db(|conn| {
        let nodes = store::titlebar_list(conn)?;
        let tools: HashSet<String> = nodes
            .iter()
            .filter(|n| n.is_tool())
            .map(|n| n.ref_id.clone())
            .collect();
        let modules: Vec<ExtensionModuleInfo> = store::module_list(conn)?
            .into_iter()
            .map(|m| {
                let natural = natural_module_members(conn, &ctx.packages, &m.id)?;
                let members = store::module_member_order(conn, &m.id, &natural)?;
                let mut info: ExtensionModuleInfo = m.into();
                info.members = members;
                Ok(info)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut level2 = Vec::new();
        for kind in ["tool", "plugin"] {
            level2.push(Level2OrderInfo {
                kind,
                entries: store::level2_order(conn, kind)?
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            });
        }
        Ok((tools, modules, level2))
    })?;

    // 策略摘要一次算完：每个包单独读一次库的话，扩展一多就是 N 次加锁。
    let policy_summaries = state.with_db(|conn| {
        let mut map = HashMap::new();
        for package in &ctx.packages {
            if let Some(summary) =
                super::policy::summary_for(conn, package, &state.extension_policy)?
            {
                map.insert(package.id().to_string(), summary);
            }
        }
        Ok(map)
    })?;

    // 第 3 层的可见性开关一次读完，再按动作查表。
    let hidden_actions = state.with_db(|conn| super::visibility::hidden_actions(conn))?;

    // 能力状态同样一次算完：每个包读一次授权行，不按卡片逐条读库。
    // 首次启用确认也在这里一起读：面板要靠 `approved` 决定点开关时先弹哪个框。
    let (capability_details, mcp_approved) = state.with_db(|conn| {
        let mut map = HashMap::new();
        let mut approved = HashMap::new();
        for package in &ctx.packages {
            let enabled = if package.is_plugin() {
                ctx.enabled_plugins.contains(package.id())
            } else {
                true
            };
            map.insert(
                package.id().to_string(),
                super::capability::detail_of(conn, package, enabled)?,
            );
            if package.manifest.mcp.is_some() {
                approved.insert(
                    package.id().to_string(),
                    super::runtime::mcp_approved(conn, package)?,
                );
            }
        }
        Ok((map, approved))
    })?;

    let mut list = ExtensionList {
        enabled: true,
        ready: true,
        workspace_ready: matches!(ctx.access, Access::Ready(_)),
        packages: Vec::new(),
        modules,
        level2,
        errors: ctx.errors.iter().map(ToString::to_string).collect(),
        shadowed: ctx.shadowed,
        inactive_links: Vec::new(),
    };
    for package in &ctx.packages {
        let m = &package.manifest;
        let window_open = state.extension_windows.is_open(&m.id);
        let enabled = if package.is_plugin() {
            ctx.enabled_plugins.contains(&m.id)
        } else {
            true
        };
        let module_ids = ctx.links.get(&m.id).cloned().unwrap_or_default();
        list.packages.push(ExtensionInfo {
            id: m.id.clone(),
            kind: match m.kind {
                ExtensionKind::Tool => "tool",
                ExtensionKind::Plugin => "plugin",
            },
            name: m.name.clone(),
            version: m.version.clone(),
            description: m.description.clone(),
            module_ids,
            icon: m.icon.clone(),
            icon_data_url: icon_data_url(package),
            scope: scope_str(package.scope),
            built_in: package.built_in,
            enabled,
            linked: ctx.linked_ids.contains(&m.id),
            window_open,
            in_titlebar: in_titlebar.contains(&m.id),
            path: display(&package.root),
            capabilities: m
                .capabilities
                .iter()
                .map(|capability| capability.as_str())
                .collect(),
            requested_capabilities: capability_details
                .get(&m.id)
                .map(|detail| detail.requested.iter().map(|c| c.id).collect())
                .unwrap_or_default(),
            capability: capability_details.get(&m.id).cloned().ok_or_else(|| {
                crate::error::KivaiError::Msg(format!(
                    "扩展「{}」的能力状态没有算出来。",
                    m.id
                ))
            })?,
            policy: policy_summaries.get(&m.id).cloned(),
            mcp: m.mcp.as_ref().map(|spec| McpInfo {
                command: spec.command.clone(),
                args: spec.args.clone(),
                env_names: spec.env.keys().cloned().collect(),
                command_hash: spec.command_hash(),
                // 内置包免确认；用户包看表。`mcp_approved` 对不要求确认的包
                // 本来也返回 true，这里再判一次只是让字段的来源一眼能看懂。
                approved: package.built_in
                    || mcp_approved.get(&m.id).copied().unwrap_or(false),
            }),
            ui: m.ui.as_ref().map(ui_info),
            actions: m
                .actions
                .iter()
                .map(|a| ActionInfo {
                    id: a.id.clone(),
                    title: a.title.clone(),
                    description: a.description.clone(),
                    expose: expose_str(a.expose),
                    requires_window: a.requires_window,
                    needs_confirmation: a.needs_confirmation,
                    kind: a.exec.kind_str(),
                    model_enabled: a.expose.allows_model()
                        && !hidden_actions
                            .get(&m.id)
                            .is_some_and(|set| set.contains(&a.id)),
                })
                .collect(),
        });
    }

    // 关联记录里没成为 `packages` 那几个：目录没了、清单坏了，或者被**另一个
    // 目录**里同 id 的包覆盖。它们仍然要出现在管理器里，否则用户没有任何入口
    // 移除这条坏关联。
    let linked_rows = state.with_db(|conn| store::linked_list(conn))?;
    for row in linked_rows {
        let canon = std::fs::canonicalize(Path::new(&row.root));
        // 只看「这个目录里的包是不是正在跑」，不看它以什么 scope 跑：同一个目录
        // 可以同时是项目/工作目录扫描根和用户关联的对象（项目与工作目录同根时
        // 发现流程只保留 Project 那一份）。那种情况关联是生效的，不该报成
        // 「同 id 的包优先级更高」（用户 2026-11-06 看到的假提示）。
        let active = match &canon {
            Ok(canon) => ctx.packages.iter().any(|p| {
                p.id() == row.extension_id.as_str() && p.root.as_path() == canon.as_path()
            }),
            Err(_) => false,
        };
        if active {
            continue;
        }
        let reason = match &canon {
            Ok(canon) if canon.is_dir() => {
                if let Some(winner) = ctx.packages.iter().find(|p| p.id() == row.extension_id.as_str()) {
                    format!("同 id 的包优先级更高：{}", display(&winner.root))
                } else {
                    "没有加载：清单校验失败，见上面的错误".to_string()
                }
            }
            _ => format!("关联目录不存在：{}", display(Path::new(&row.root))),
        };
        list.inactive_links.push(InactiveLinkInfo {
            extension_id: row.extension_id,
            kind: row.kind,
            path: display(Path::new(&row.root)),
            reason,
        });
    }

    Ok(list)
}

fn scope_str(scope: crate::tools::ToolScope) -> &'static str {
    match scope {
        crate::tools::ToolScope::Global => "global",
        crate::tools::ToolScope::Workspace => "workspace",
        crate::tools::ToolScope::Project => "project",
    }
}

fn expose_str(expose: Expose) -> &'static str {
    match expose {
        Expose::Both => "both",
        Expose::Model => "model",
        Expose::Ui => "ui",
    }
}

fn ui_info(ui: &UiSpec) -> UiInfo {
    UiInfo {
        mode: ui.mode.as_str(),
        host: ui.host.as_str(),
        title: ui.title.clone(),
        entry: ui.entry.clone(),
        width: ui.width,
        height: ui.height,
        min_width: ui.min_width,
        min_height: ui.min_height,
    }
}

// ─────────────────────────── 扩展模块 ───────────────────────────

/// 新建一个模块。工具和插件各一套，`kind` 由当前页签决定。
#[tauri::command]
pub async fn add_extension_module(
    state: State<'_, AppState>,
    session_id: Option<String>,
    kind: String,
    name: String,
) -> Result<ExtensionModuleInfo> {
    // 建模块只写库，不碰工作目录：门禁没到 `Ready` 也照常可用。
    // `session_id` 留在签名里是为了前端不用改调用；这里不再拿它查门禁。
    let _ = session_id;
    state.with_db(|conn| Ok(store::module_add(conn, &kind, &name)?.into()))
}

/// 改名只改扩展面板里的模块名。标题栏已经引用的模块不会跟着变——标题栏
/// 是独立快照，改名要去「管理组件」里做。
#[tauri::command]
pub async fn rename_extension_module(
    state: State<'_, AppState>,
    module_id: String,
    name: String,
) -> Result<ExtensionModuleInfo> {
    state.with_db(|conn| Ok(store::module_rename(conn, &module_id, &name)?.into()))
}

/// 把一个已发现的扩展加进模块。工具模块只收工具，插件模块只收插件。
#[tauri::command]
pub async fn add_extension_to_module(
    state: State<'_, AppState>,
    session_id: Option<String>,
    module_id: String,
    extension_id: String,
) -> Result<ExtensionModuleInfo> {
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id.as_str())
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。")))?;
    let built_in = package.built_in;
    let kind = package.manifest.kind.as_str();
    state.with_db(|conn| {
        let target = store::module_get(conn, &module_id)?
            .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()))?;
        if built_in && !target.built_in {
            return fail("开元工具和插件的模块归属固定，不能放到自建模块里。");
        }
        if !built_in && target.built_in {
            return fail(
                "开元模块只放开元扩展；自建的工具/插件请放进「自建工具/自建插件」分类里的模块。",
            );
        }
        Ok(store::link_add(conn, &extension_id, kind, &module_id)?.into())
    })
}

/// 把一个工具/插件从一个模块拖到另一个模块（真移动）。
///
/// 只改模块成员表：扩展包、文件、标题栏引用都不动。开元扩展和开元模块的
/// 成员固定，后端直接拒绝，不能只靠前端不画拖拽手柄。
#[tauri::command]
pub async fn move_extension_between_modules(
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
    from_module_id: String,
    to_module_id: String,
    index: Option<usize>,
) -> Result<ExtensionModuleInfo> {
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id.as_str())
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。")))?;
    if package.built_in {
        return fail("开元工具和插件的模块归属固定，不能移动。");
    }
    if from_module_id == to_module_id {
        return fail("来源模块和目标模块是同一个。");
    }
    let kind = package.manifest.kind.as_str();
    state.with_db(|conn| {
        let from = store::module_get(conn, &from_module_id)?
            .ok_or_else(|| crate::error::KivaiError::Msg("来源模块不存在。".into()))?;
        let to = store::module_get(conn, &to_module_id)?
            .ok_or_else(|| crate::error::KivaiError::Msg("目标模块不存在。".into()))?;
        if from.built_in || to.built_in {
            return fail("开元模块的成员固定，不能移入或移出。");
        }
        let target =
            store::link_move(conn, &extension_id, kind, &from_module_id, &to_module_id)?;
        if let Some(index) = index {
            reorder_module_member(conn, &ctx.packages, &to_module_id, &extension_id, index)?;
        }
        Ok(target.into())
    })
}

/// 把一个工具/插件从模块里挪到「自建工具/自建插件」下面直接放。
///
/// 根级和模块互斥：挪到分类下会离开它所有的模块。`index` 是二级顺序里的
/// 落点（拖到两个条目之间），`None` 表示放末尾。开元扩展拒绝。
#[tauri::command]
pub async fn move_extension_to_root(
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
    from_module_id: Option<String>,
    index: Option<usize>,
) -> Result<()> {
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id.as_str())
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。")))?;
    if package.built_in {
        return fail("开元工具和插件的归属固定，不能移动。");
    }
    let kind = package.manifest.kind.as_str();
    state.with_db(|conn| {
        if let Some(from) = from_module_id.as_deref() {
            let module = store::module_get(conn, from)?
                .ok_or_else(|| crate::error::KivaiError::Msg("来源模块不存在。".into()))?;
            if module.built_in || module.kind != kind {
                return fail("不能从这个模块移到分类下。");
            }
        }
        store::link_to_root(conn, &extension_id, kind, index)
    })
}

/// 保存「自建工具/自建插件」二级条目的顺序。
///
/// 条目是模块或直接挂在分类下的工具/插件。开元分类固定，不经过这里；只认
/// 当前真实存在的条目，过期的 token 会被丢掉。
#[tauri::command]
pub async fn reorder_extension_level2(
    state: State<'_, AppState>,
    session_id: Option<String>,
    kind: String,
    entries: Vec<Level2EntryRef>,
) -> Result<()> {
    // 只保存顺序，和文件、命令无关；`session_id` 留在签名里兼容调用方。
    let _ = session_id;
    let kind = kind.trim();
    if !matches!(kind, "tool" | "plugin") {
        return fail("模块类型只能是 tool 或 plugin。");
    }
    let entries: Vec<store::Level2Entry> = entries.into_iter().map(Into::into).collect();
    state.with_db(|conn| store::level2_save(conn, kind, &entries))
}

/// 保存一个模块里卡片的顺序（拖拽调位置）。
///
/// 只接受自建、非锁定的模块；`extension_ids` 按从前往后的完整顺序传，后端
/// 只认当前真实成员，过期/不认识的 id 丢掉、漏掉的补在末尾。
#[tauri::command]
pub async fn reorder_extension_module_members(
    state: State<'_, AppState>,
    session_id: Option<String>,
    module_id: String,
    extension_ids: Vec<String>,
) -> Result<()> {
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    state.with_db(|conn| {
        let module = store::module_get(conn, &module_id)?
            .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()))?;
        if module.built_in {
            return fail("开元模块的成员固定，不能调整顺序。");
        }
        if module.locked {
            return fail("固定模块里的插件顺序不能调整。");
        }
        let natural = natural_module_members(conn, &ctx.packages, &module_id)?;
        store::module_member_order_save(conn, &module_id, &natural, &extension_ids)?;
        Ok(())
    })
}

// ─────────────────────────── 标题栏节点 ───────────────────────────

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TitlebarNodeInfo {
    pub id: String,
    pub parent_id: Option<String>,
    /// `component` / `module` / `tool`
    pub kind: String,
    /// component = 自己的 id；module = 模块名；tool = 扩展 id。
    pub ref_id: String,
    pub label: String,
    pub sort: i64,
}

impl From<store::TitlebarNode> for TitlebarNodeInfo {
    fn from(n: store::TitlebarNode) -> Self {
        Self {
            id: n.id,
            parent_id: n.parent_id,
            kind: n.kind,
            ref_id: n.ref_id,
            label: n.label,
            sort: n.sort,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TitlebarAddResult {
    pub node: TitlebarNodeInfo,
    /// 添加之前，这个工具已经在这些位置。只提示，不阻止重复。
    pub duplicates: Vec<String>,
}

/// 读整棵标题栏树。它只记引用，没有会话/门禁状态——界面在深度AI 关闭时
/// 自己把整块隐藏起来。
#[tauri::command]
pub async fn list_titlebar_nodes(
    state: State<'_, AppState>,
) -> Result<Vec<TitlebarNodeInfo>> {
    state.with_db(|conn| {
        Ok(store::titlebar_list(conn)?
            .into_iter()
            .map(Into::into)
            .collect())
    })
}

/// 加一个标题栏节点。
///
/// `tool` 必须指向本次会话里真实发现、且 `kind=tool` 的扩展；插件在标题栏里
/// 永远加不进来（不是靠前端不画按钮）。`parent_id` 为 `None` 时直接放到根上，
/// 此时这个工具本身就相当于一个标题栏组件；如果父节点是模块，这个工具还必须
/// 属于那个模块。
///
/// `module` 的 `ref_id` 是扩展面板里**工具模块的 id**。加进来时会把这个模块
/// 当前的工具成员复制成标题栏自己的工具引用；之后标题栏改名、增删引用都不
/// 回写扩展面板，反过来也一样。模块也可以直接放在根上，同样相当于一个组件。
#[tauri::command]
pub async fn add_titlebar_node(
    state: State<'_, AppState>,
    session_id: Option<String>,
    parent_id: Option<String>,
    kind: String,
    ref_id: String,
    label: Option<String>,
) -> Result<TitlebarAddResult> {
    let kind = kind.trim().to_string();
    if kind == "tool" {
        let sid = session_id.ok_or_else(|| {
            crate::error::KivaiError::Msg("加工具到标题栏要先有当前会话。".into())
        })?;
        if !manifest::valid_ext_id(&ref_id) {
            return fail("扩展 id 不合法。");
        }
        let ctx = access_and_packages(&state, Some(&sid))?;
        let package = ctx
            .packages
            .iter()
            .find(|p| p.id() == ref_id.as_str())
            .ok_or_else(|| {
                crate::error::KivaiError::Msg(format!("找不到扩展「{ref_id}」。"))
            })?;
        if !package.is_tool() {
            return fail("插件不能加到标题栏；它没有界面，只有开关。");
        }
        let label = label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| package.manifest.name.clone());
        return state.with_db(|conn| {
            // 模块下只能引用属于这个模块的工具；模块来源没了就拒绝再加新引用，
            // 已经存在的引用不动（标题栏是独立快照）。
            if let Some(pid) = parent_id.as_deref() {
                if let Some(parent) = store::titlebar_node(conn, pid)? {
                    if parent.is_module() {
                        let source = store::module_get(conn, &parent.ref_id)?.ok_or_else(|| {
                            crate::error::KivaiError::Msg(
                                "这个标题栏模块的来源已经不在扩展面板里，不能再加新引用。"
                                    .into(),
                            )
                        })?;
                        if source.kind != "tool" {
                            return fail("插件模块不能放到标题栏。");
                        }
                        let members = store::module_members(conn, &source.id)?;
                        if !members.iter().any(|m| m == &ref_id) {
                            return fail(format!(
                                "「{}」不在扩展模块「{}」里；先去右侧扩展面板把它加进这个模块。",
                                package.manifest.name, source.name
                            ));
                        }
                    }
                }
            }
            let duplicates = store::titlebar_tool_locations(conn, &ref_id)?;
            let node = store::titlebar_add(
                conn,
                parent_id.as_deref(),
                "tool",
                &ref_id,
                &label,
            )?;
            Ok(TitlebarAddResult {
                node: node.into(),
                duplicates,
            })
        });
    }

    if kind == "module" {
        let sid = session_id.ok_or_else(|| {
            crate::error::KivaiError::Msg("加模块到标题栏要先有当前会话。".into())
        })?;
        let ctx = access_and_packages(&state, Some(&sid))?;
        let module = state.with_db(|conn| store::module_get(conn, ref_id.trim()))?.ok_or_else(
            || crate::error::KivaiError::Msg("找不到这个扩展模块。".into()),
        )?;
        if module.kind != "tool" {
            return fail("插件模块不能放到标题栏；标题栏只放工具。");
        }
        let label = label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| module.name.clone());
        return state.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let node = store::titlebar_add(
                &tx,
                parent_id.as_deref(),
                "module",
                &module.id,
                &label,
            )?;
            // 把模块当前的工具成员拷成标题栏自己的引用。之后两边各改各的。
            for id in store::module_members(&tx, &module.id)? {
                let Some(package) = ctx
                    .packages
                    .iter()
                    .find(|p| p.id() == id.as_str() && p.is_tool())
                else {
                    continue;
                };
                store::titlebar_add(
                    &tx,
                    Some(&node.id),
                    "tool",
                    package.id(),
                    &package.manifest.name,
                )?;
            }
            tx.commit()?;
            Ok(TitlebarAddResult {
                node: node.into(),
                duplicates: Vec::new(),
            })
        });
    }

    if kind == "component" {
        let label = label
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| crate::error::KivaiError::Msg("组件要有名字。".into()))?;
        return state.with_db(|conn| {
            let node = store::titlebar_add(conn, None, "component", &label, &label)?;
            Ok(TitlebarAddResult {
                node: node.into(),
                duplicates: Vec::new(),
            })
        });
    }

    fail("标题栏节点类型只能是 component、module 或 tool。")
}

#[tauri::command]
pub async fn rename_titlebar_node(
    state: State<'_, AppState>,
    id: String,
    label: String,
) -> Result<TitlebarNodeInfo> {
    state.with_db(|conn| Ok(store::titlebar_rename(conn, &id, &label)?.into()))
}

#[tauri::command]
pub async fn delete_titlebar_node(
    state: State<'_, AppState>,
    id: String,
) -> Result<()> {
    state.with_db(|conn| store::titlebar_delete(conn, &id))
}

/// 同一层重新排序。前端把这一层当前的完整 id 顺序发回来。
#[tauri::command]
pub async fn reorder_titlebar_nodes(
    state: State<'_, AppState>,
    parent_id: Option<String>,
    ids: Vec<String>,
) -> Result<()> {
    state.with_db(|conn| store::titlebar_reorder(conn, parent_id.as_deref(), &ids))
}

/// 把标题栏恢复成随安装包发布的默认布局（「管理组件」里的「恢复默认」）。
///
/// 和全新安装走同一份 `builtin-titlebar.json`、同一个 [`titlebar_default::seed`]：
/// 先清掉现有节点，再按文件顺序重建。只动标题栏这一层引用——扩展包、模块成员
/// 和清单都不碰；恢复出来的节点也还是普通节点，之后照常改名、增删、排序。
///
/// 默认文件缺失/写坏时**直接返回错误，不清空现有标题栏**：宁可恢复失败，
/// 也不能把用户的标题栏清成一片空白。
#[tauri::command]
pub async fn restore_default_titlebar(
    state: State<'_, AppState>,
) -> Result<Vec<TitlebarNodeInfo>> {
    let defaults = titlebar_default::load(runtime::install_dir().as_deref()).ok_or_else(|| {
        crate::error::KivaiError::Msg(
            "随安装包发布的默认标题栏（builtin-titlebar.json）缺失或写坏了，没有动现有标题栏。"
                .into(),
        )
    })?;
    state.with_db(|conn| {
        titlebar_default::seed(conn, &defaults)?;
        Ok(store::titlebar_list(conn)?
            .into_iter()
            .map(Into::into)
            .collect())
    })
}

/// 插件开关。只有发现的插件能改；工具没有开关。
#[tauri::command]
pub async fn set_extension_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
    enabled: bool,
) -> Result<()> {
    if !manifest::valid_ext_id(&extension_id) {
        return fail("扩展 id 不合法。");
    }
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id.as_str())
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。")))?;
    if !package.is_plugin() {
        return fail("只有插件有开关；工具窗口是从标题栏或管理器打开的。");
    }
    // MCP 插件第一次打开前要确认「它会启动什么命令」。前端会先弹确认框，这条
    // 是兜底：界面状态过期、别处调用都不能绕过它。
    if enabled {
        state.with_db(|conn| super::runtime::ensure_mcp_enable_allowed(conn, package))?;
    }
    // 策略插件没有有效授权就不能打开：开着却什么都不放行，用户会以为它在工作。
    // 前端在打开之前会先弹授权框，这一条是兜底（界面状态过期、别处调用）。
    if enabled && package.has_capability(Capability::PolicyAutoApprove) {
        let valid = state.with_db(|conn| super::policy::has_valid_grant(conn, package))?;
        if !valid {
            return fail("这个插件要先授权自动放行范围，再打开开关。");
        }
    }
    // 开关和授权必须一致：开着却没有任何能力，管理器只会显示「开 + 待授权」。
    // 前端会先弹能力对话框，这条是后端兜底。
    if enabled {
        let (needs, missing) = state.with_db(|conn| {
            let needs = super::capability::needs_approval(conn, package)?;
            let missing: Vec<&'static str> = super::capability::missing(conn, package)?
                .into_iter()
                .map(|c| c.title())
                .collect();
            Ok((needs, missing))
        })?;
        if needs {
            let names = if missing.is_empty() {
                "它申请的能力".to_string()
            } else {
                missing.join("、")
            };
            return fail(format!(
                "扩展「{}」要先授权能力（{names}）才能打开开关。",
                package.manifest.name
            ));
        }
    }
    let mut next_enabled = ctx.enabled_plugins.clone();
    if enabled {
        next_enabled.insert(extension_id.clone());
    } else {
        next_enabled.remove(&extension_id);
    }
    state.with_db(|conn| {
        store::set_plugin_enabled(conn, &extension_id, enabled)?;
        state
            .extension_policy
            .refresh(conn, &ctx.packages, &next_enabled);
        Ok(())
    })?;
    let _ = app.emit(POLICY_CHANGED_EVENT, ());
    // 中转插件的开关就是宿主服务的开关：关掉时端口立刻停、未投递结果作废；
    // 打开时先补投上次的结果，再开始接对端的连接。
    if extension_id == crate::relay::PLUGIN_ID {
        let relay = state.relay.clone();
        if enabled {
            if let Err(e) = relay.enable(app.clone()).await {
                // 起不来就别把插件留在「开」的位置：用户会以为中转在工作。
                state.with_db(|conn| store::set_plugin_enabled(conn, &extension_id, false))?;
                return fail(format!("中转没能启动：{e}"));
            }
        } else if let Err(e) = relay.disable(Some(app.clone())).await {
            eprintln!("[relay] 关闭失败：{e}");
        }
    }
    Ok(())
}

/// 关联一个外部扩展包的结果。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPackageInfo {
    pub extension_id: String,
    pub name: String,
    /// `tool` / `plugin`
    pub kind: &'static str,
    /// 这个插件声明了本地 MCP 服务器，已经自动钉进「MCP（自建）」。面板据此
    /// 跳过「放进你刚点的那个模块」这一步。
    pub mcp: bool,
    /// 关联后会被它覆盖的同 id 包（工作目录/安装目录里的）。只提示，不阻止。
    pub shadows: Vec<String>,
}

/// 把一个任意目录关联成扩展包。
///
/// **只写一条路径，不复制文件。** 目录本身必须是一个合法的包：里面有
/// `extension.json`，目录名等于清单 id，清单的 kind 说明它是工具还是插件。
/// 内置包（安装目录下）不能被关联；同一个 id 已经关联过就拒绝。
#[tauri::command]
pub async fn add_extension_package(
    state: State<'_, AppState>,
    session_id: Option<String>,
    path: String,
) -> Result<LinkedPackageInfo> {
    let path = path.trim().to_string();
    if path.is_empty() {
        return fail("先选一个扩展包目录（里面有 extension.json 的那一层）。");
    }
    if path.chars().count() > store::MAX_LINKED_ROOT_CHARS {
        return fail(format!(
            "路径太长（最多 {} 个字符）。",
            store::MAX_LINKED_ROOT_CHARS
        ));
    }
    let ctx = access_and_packages(&state, session_id.as_deref())?;

    let package = super::discovery::load_standalone(Path::new(&path))
        .map_err(|e| crate::error::KivaiError::Msg(e.to_string()))?;

    // 安装目录是程序自己的地方：内置包只读，不把同一个目录再关联一遍。
    if let Some(install) = runtime::install_dir().and_then(|p| std::fs::canonicalize(p).ok()) {
        if package.root.starts_with(&install) {
            return fail("安装目录里的扩展是内置的，只读，不需要关联。");
        }
    }

    let id = package.id().to_string();
    let existing_link = state.with_db(|conn| {
        Ok(store::linked_list(conn)?
            .into_iter()
            .find(|link| link.extension_id == id))
    })?;
    if let Some(link) = existing_link {
        return fail(format!(
            "「{id}」已经关联过：{}。先移除旧的那条关联，再关联新的。",
            display(Path::new(&link.root))
        ));
    }

    let mut shadows = Vec::new();
    if let Some(existing) = ctx.packages.iter().find(|p| p.id() == id.as_str()) {
        if existing.root == package.root {
            return fail(format!("「{}」已经在这个列表里了。", package.manifest.name));
        }
        // 全局扩展目录/安装目录里的同 id 包会被关联层覆盖；提示一声，不阻止。
        shadows.push(format!("{} @ {}", existing.id(), display(&existing.root)));
    }

    let kind = package.manifest.kind.as_str();
    let root = package.root.to_string_lossy().to_string();
    let is_mcp_plugin = package.is_plugin() && package.manifest.mcp.is_some();
    let linked_root = root.clone();
    state.with_db(|conn| {
        // 之前从管理器移除过同一个包：重新添加就是明确的“要回来”。
        store::allow_extension(conn, &id)?;
        store::linked_add(conn, &id, kind, &linked_root)?;
        if is_mcp_plugin {
            // 装完立刻钉进「MCP（自建）」，面板刷新后就能看见。钉失败（模块满）
            // 退回默认模块，不让装包跟着失败——下一轮发现还会再试一次。
            if let Err(e) = store::pin_mcp_package(conn, &id) {
                eprintln!("[扩展] 把 MCP 插件「{id}」钉进固定模块失败：{e}");
                store::ensure_user_package_module(conn, &id, kind)?;
            }
        }
        Ok(())
    })?;

    Ok(LinkedPackageInfo {
        extension_id: id,
        name: package.manifest.name.clone(),
        kind,
        mcp: is_mcp_plugin,
        shadows,
    })
}

/// 用户确认过「这个本地 MCP 插件会启动什么」。
///
/// 记录的是**当前这份命令哈希 + 当前包根目录**。命令改了、包挪了，这条记录就
/// 对不上，下次打开开关还要再问一遍——确认的是「运行这个命令」，不是「信任这个
/// 名字」。内置包免确认，直接返回。
#[tauri::command]
pub async fn extension_mcp_approve(
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
) -> Result<()> {
    if !manifest::valid_ext_id(&extension_id) {
        return fail("扩展 id 不合法。");
    }
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id.as_str())
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。")))?;
    if !package.is_plugin() {
        return fail("只有插件能声明本地 MCP 服务器。");
    }
    if package.manifest.mcp.is_none() {
        return fail(format!("「{}」没有声明本地 MCP 服务器。", package.manifest.name));
    }
    if package.built_in {
        return Ok(());
    }
    let (hash, root) = runtime::mcp_approval_target(package)
        .ok_or_else(|| crate::error::KivaiError::Msg("这个插件没有可确认的启动命令。".into()))?;
    state.with_db(|conn| store::mcp_approval_set(conn, package.id(), &hash, &root))?;
    Ok(())
}

/// 只解析、不入库的包信息，给「装包前先看清楚」用。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageInspection {
    pub extension_id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// `tool` / `plugin`
    pub kind: &'static str,
    /// 本地 MCP 服务器会启动什么。不是 MCP 包时为 `None`。
    pub mcp: Option<McpPreview>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPreview {
    pub command: String,
    pub args: Vec<String>,
    /// 只给键名。值可能含密钥，装包预览不需要看。
    pub env_names: Vec<String>,
}

/// 读一个扩展包目录，**不登记、不落库**。
///
/// 装包/关联之前先让用户看一眼：MCP 插件会启动什么命令、是不是一个包。
/// 校验规则和真正加载时同一套（[`super::discovery::load_standalone`]），
/// 所以预览通过了、装的时候才不会被另一套规则拒掉。
#[tauri::command]
pub async fn inspect_extension_package(path: String) -> Result<PackageInspection> {
    let path = path.trim();
    if path.is_empty() {
        return fail("先选一个扩展包目录（里面有 extension.json 的那一层）。");
    }
    let package = super::discovery::load_standalone(Path::new(path))
        .map_err(|e| crate::error::KivaiError::Msg(e.to_string()))?;
    let m = &package.manifest;
    Ok(PackageInspection {
        extension_id: m.id.clone(),
        name: m.name.clone(),
        version: m.version.clone(),
        description: m.description.clone(),
        kind: m.kind.as_str(),
        mcp: m.mcp.as_ref().map(|spec| McpPreview {
            command: spec.command.clone(),
            args: spec.args.clone(),
            env_names: spec.env.keys().cloned().collect(),
        }),
    })
}

/// 关闭某个扩展已经打开的工具视图（两种形态都可能有历史残留）。
fn close_extension_window(app: &AppHandle, state: &AppState, extension_id: &str) {
    for host in state.extension_hosts.remove_by_extension(extension_id) {
        state.extension_ui_pending.clear_host(host.key());
        state.extension_windows.close(&host.extension_id);
        // 只对原生宿主关系统窗口。内嵌宿主的 label 不是窗口，绝不能拿它去关。
        if host.host == UiHost::Window
            && let Some(window) = app.get_webview_window(&host.label)
        {
            let _ = window.close();
        }
    }
    notify_hosts(app);
}

/// 把一个自建扩展从管理器里移除。
///
/// 删关联行、模块成员、标题栏工具引用，并记下移除标记（扫描目录里的包下次
/// 加载也不会再出现）；**不删磁盘文件**，插件开关和扩展私有存储保留。重新
/// 通过模块上的「+」添加同一个包会解除标记。已经打开的工具窗口先关掉。
#[tauri::command]
pub async fn remove_extension_package(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
) -> Result<()> {
    if !manifest::valid_ext_id(&extension_id) {
        return fail("扩展 id 不合法。");
    }
    let ctx = access_and_packages(&state, session_id.as_deref())?;
    if let Some(package) = ctx.packages.iter().find(|p| p.id() == extension_id.as_str()) {
        if package.built_in {
            return fail("开元工具和插件只读，不能移除。");
        }
    } else {
        // 没出现在本轮列表里：只有还留着一条坏关联时才允许清掉它。
        let linked = state.with_db(|conn| {
            Ok(store::linked_list(conn)?
                .iter()
                .any(|link| link.extension_id == extension_id))
        })?;
        if !linked {
            return fail("找不到这个扩展；刷新一下列表。");
        }
    }

    close_extension_window(&app, &state, &extension_id);
    state.with_db(|conn| store::forget_extension(conn, &extension_id))?;
    // 移除的是当前应用的来源时，主窗口恢复默认外观。
    appearance::reset_if_source(&app, &state, &extension_id)?;
    Ok(())
}

/// 删除一个自建模块，连同模块里的所有扩展一起移除。开元模块由 `store`
/// 直接拒绝。返回前会关掉这些扩展已经打开的工具窗口。
#[tauri::command]
pub async fn remove_extension_module(
    app: AppHandle,
    state: State<'_, AppState>,
    module_id: String,
) -> Result<()> {
    let module = state.with_db(|conn| {
        store::module_get(conn, &module_id)?
            .ok_or_else(|| crate::error::KivaiError::Msg("模块不存在。".into()))
    })?;
    if module.built_in {
        return fail("开元模块不能删除。");
    }
    let members = state.with_db(|conn| store::module_members(conn, &module_id))?;
    for id in &members {
        close_extension_window(&app, &state, id);
    }
    state.with_db(|conn| store::module_delete(conn, &module_id))?;
    Ok(())
}

/// 扩展私有存储：读。
#[tauri::command]
pub async fn extension_storage_get(
    webview: Webview,
    state: State<'_, AppState>,
    key: String,
    process_id: Option<String>,
) -> Result<Option<String>> {
    let host = resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id.as_deref(),
    )?;
    if key.is_empty() || key.chars().count() > store::MAX_KEY_CHARS {
        return fail(format!(
            "存储 key 不能为空，最长 {} 个字符。",
            store::MAX_KEY_CHARS
        ));
    }
    state.with_db(|conn| store::storage_get(conn, &host.extension_id, &key))
}

/// 扩展私有存储：写。上限 64 KB（按 value 的 UTF-8 字节数算）。
#[tauri::command]
pub async fn extension_storage_set(
    webview: Webview,
    state: State<'_, AppState>,
    key: String,
    value: String,
    process_id: Option<String>,
) -> Result<()> {
    let host = resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id.as_deref(),
    )?;
    state.with_db(|conn| store::storage_set(conn, &host.extension_id, &key, &value))
}

// ─────────────────────────── 窗口命令 ───────────────────────────

/// 按调用窗口 + 可选进程 id 解析宿主。这是所有工具 UI 命令唯一的鉴权入口。
pub(crate) fn resolve_host(
    hosts: &HostRegistry,
    caller_label: &str,
    process_id: Option<&str>,
) -> Result<Arc<HostWindow>> {
    match process_id {
        Some(pid) => {
            if caller_label != MAIN_LABEL {
                return fail("内嵌工具进程只能从主窗口访问。");
            }
            let host = hosts
                .get_embedded(pid)
                .ok_or_else(|| crate::error::KivaiError::Msg("这个内嵌工具进程不存在。".into()))?;
            if host.owner_label != MAIN_LABEL {
                return fail("这个内嵌工具进程不属于主窗口。");
            }
            Ok(host)
        }
        None => hosts
            .get_native(caller_label)
            .ok_or_else(|| crate::error::KivaiError::Msg("这个窗口不是工具窗口。".into())),
    }
}

/// 主 webview 的准入：只看 label。
///
/// **不能再用 `WebviewWindow` 参数来判断**：主窗口一旦有了子 webview（浏览器
/// 标签页），Tauri 的 `is_webview_window()` 就不再成立，`CommandArg for
/// WebviewWindow` 会在参数解析阶段直接失败。所以主窗口这边的命令一律收
/// `tauri::Webview`，再按 label 认人。
pub(crate) fn require_main(label: &str) -> Result<()> {
    if label != MAIN_LABEL {
        return fail("这个命令只能从主窗口调用。");
    }
    Ok(())
}

/// [`require_main`] 的 Webview 版本。子 webview（`browser-<tab>`）和扩展窗口
/// （`ext-<id>`）都过不了这一关。
pub(crate) fn require_main_webview(webview: &Webview) -> Result<()> {
    require_main(webview.label())
}

pub(crate) fn require_embedded_main(
    state: &AppState,
    process_id: &str,
) -> Result<Arc<HostWindow>> {
    let host = state
        .extension_hosts
        .get_embedded(process_id)
        .ok_or_else(|| crate::error::KivaiError::Msg("这个内嵌工具进程不存在。".into()))?;
    if host.owner_label != MAIN_LABEL {
        return fail("这个内嵌工具进程不属于主窗口。");
    }
    Ok(host)
}

/// 终端命令的**唯一**准入点：这个内嵌进程必须是「Kivai 自己画的终端」，
/// 而且它所属的包必须是安装目录里的内置包。
///
/// 这里出现 `built_in` 是 `manifest.rs` 那条「不提供只给内置包用的后门」的
/// 唯一例外。它不授予包任何能力：终端没有桥方法、没有动作、包代码不运行，
/// 命令只能由主窗口里 Kivai 自己的组件发起。
pub(crate) fn require_terminal_host(
    state: &AppState,
    process_id: &str,
) -> Result<Arc<HostWindow>> {
    let host = require_embedded_main(state, process_id)?;
    if !host.is_terminal() {
        return fail("这个内嵌进程不是终端。");
    }
    if !host.package.built_in {
        return fail("终端只对安装目录里的开元工具开放。");
    }
    Ok(host)
}

/// 浏览器命令的**唯一**准入点：和 [`require_terminal_host`] 完全同构。
///
/// 浏览器没有桥方法、没有动作、包代码不运行；`browser_*` 命令只能由主 webview
/// 里 Kivai 自己的组件发起。远程页面即使拿到 `__TAURI_INTERNALS__` 也过不了
/// 主 webview 的 label 检查，更别提这里的进程/内置包两道。
pub(crate) fn require_browser_host(
    state: &AppState,
    process_id: &str,
) -> Result<Arc<HostWindow>> {
    let host = require_embedded_main(state, process_id)?;
    if !host.is_browser() {
        return fail("这个内嵌进程不是浏览器。");
    }
    if !host.package.built_in {
        return fail("浏览器只对安装目录里的开元工具开放。");
    }
    Ok(host)
}

fn label_for(id: &str) -> String {
    format!("{LABEL_PREFIX}{id}")
}

fn entry_relative(ui: &UiSpec) -> Option<String> {
    let p = Path::new(&ui.entry);
    let mut parts = p.components();
    match parts.next()? {
        std::path::Component::Normal(part) if part.to_string_lossy() == "ui" => {
            let rest = parts.collect::<PathBuf>();
            if rest.as_os_str().is_empty() {
                return None;
            }
            Some(rest.to_string_lossy().replace('\\', "/"))
        }
        _ => None,
    }
}

fn host_title(host: &HostWindow) -> String {
    match host.title.lock() {
        Ok(title) => title.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn validate_title(title: String) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        return fail("标题不能为空。");
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return fail(format!("标题最长 {MAX_TITLE_CHARS} 个字符。"));
    }
    if title.chars().any(char::is_control) {
        return fail("标题不能包含控制字符。");
    }
    Ok(title.to_string())
}

fn window_info(host: &HostWindow) -> ExtensionWindowInfo {
    ExtensionWindowInfo {
        extension_id: host.extension_id.clone(),
        name: host.package.manifest.name.clone(),
        title: host_title(host),
        entry_url: host.entry_url(),
        icon: host.package.manifest.icon.clone(),
        window_label: host.label.clone(),
        capabilities: host
            .package
            .manifest
            .capabilities
            .iter()
            .map(|capability| capability.as_str())
            .collect(),
    }
}

fn process_info(host: &HostWindow) -> EmbeddedProcessInfo {
    EmbeddedProcessInfo {
        process_id: host.process_id.clone().unwrap_or_default(),
        extension_id: host.extension_id.clone(),
        name: host.package.manifest.name.clone(),
        title: host_title(host),
        mode: host.ui_mode().as_str(),
        entry_url: host.entry_url(),
        icon_data_url: icon_data_url(&host.package),
        session_id: host.session_id.clone(),
        capabilities: host
            .package
            .manifest
            .capabilities
            .iter()
            .map(|capability| capability.as_str())
            .collect(),
        opened_ms: host.opened_ms,
    }
}

struct ToolUi {
    package: Arc<ExtensionPackage>,
    ui: UiSpec,
    entry: String,
}

/// 两种形态共用的校验：门禁、包、工具、`ui`、入口文件。
fn resolve_tool_ui(state: &AppState, session_id: &str, extension_id: &str) -> Result<ToolUi> {
    resolve_tool_ui_with(state, session_id, extension_id, true)
}

/// `enforce_deep_gate=false` 只给标题栏「操作文档」用：内置浏览器是宿主自己画的，
/// 不加载包代码、也没有动作，说明书不该被深度AI 开关挡住。别的工具一律走 `true`。
fn resolve_tool_ui_with(
    state: &AppState,
    session_id: &str,
    extension_id: &str,
    enforce_deep_gate: bool,
) -> Result<ToolUi> {
    if !manifest::valid_ext_id(extension_id) {
        return fail("扩展 id 不合法。");
    }
    // 先问总开关，再碰扩展目录：关着的时候连包都不该读（和 `list_extensions`
    // 同一个次序）。未分组会话的 `gate::check` 不看总开关，所以这里必须单独问。
    if enforce_deep_gate
        && !state.with_db(|conn| Ok(crate::deep::enabled(conn)))?
    {
        return fail("扩展跟着深度AI 走：先在「设置 → 深度设置」里打开深度AI。");
    }
    let ctx = access_and_packages(state, Some(session_id))?;
    // 打开窗口只看深度AI 开关。工作目录是数据边界，窗口本身不读写文件；
    // 其中真正动文件/跑程序的动作由工具层自己拒。
    if enforce_deep_gate
        && let Some(hint) = deep_switch_hint(&ctx.access)
    {
        return fail(hint);
    }
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id)
        .cloned()
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。"))) ?;
    if !package.is_tool() {
        return fail("插件没有界面。");
    }
    // 打开界面也是「使用这个扩展」：一次都没授权过的包先让用户过能力对话框。
    // 界面自己也会先弹，这里是兜底——界面状态过期或别处直接调命令时仍然拦得住。
    if state.with_db(|conn| super::capability::needs_approval(conn, &package))? {
        return fail(format!(
            "扩展「{}」要先授权它申请的能力才能打开。",
            package.manifest.name
        ));
    }
    let ui = package
        .manifest
        .ui
        .as_ref()
        .ok_or_else(|| crate::error::KivaiError::Msg("这个工具没有声明 ui。".into()))?
        .clone();
    // 终端 / 浏览器不读包里的任何文件：界面是 Kivai 自己的组件。所以没有 `ui/`
    // 目录要校验，`entry` 也固定是空串。
    if ui.mode.is_host_drawn() {
        return Ok(ToolUi {
            package,
            ui,
            entry: String::new(),
        });
    }
    let entry = entry_relative(&ui).ok_or_else(|| {
        crate::error::KivaiError::Msg("ui.entry 不是一个可服务的包内路径。".into())
    })?;
    let ui_root = package.root.join("ui");
    let root = ui_root.canonicalize().map_err(|_| {
        crate::error::KivaiError::Msg("这个工具的 ui 目录不存在。".to_string())
    })?;
    if !root.is_dir() {
        return fail("这个工具的 ui 不是目录。");
    }
    Ok(ToolUi {
        package,
        ui,
        entry,
    })
}

fn open_window_host(
    app: &AppHandle,
    state: &AppState,
    session_id: String,
    extension_id: String,
    tool: ToolUi,
    generation: u64,
) -> Result<ExtensionWindowInfo> {
    let label = label_for(&extension_id);
    if let Some(existing) = state.extension_hosts.find_by_extension(&extension_id) {
        if existing.host != UiHost::Window {
            return fail(mode_mismatch_message());
        }
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            state.extension_windows.open(&extension_id);
            return Ok(window_info(&existing));
        }
        // 窗口已经不在了，登记也一起丢掉，下面重开。
        state.extension_hosts.remove_native(&label);
        state.extension_windows.close(&extension_id);
    }

    let host = Arc::new(HostWindow {
        label: label.clone(),
        session_id,
        extension_id: extension_id.clone(),
        package: tool.package,
        entry: tool.entry,
        host: UiHost::Window,
        process_id: None,
        owner_label: label.clone(),
        title: Mutex::new(tool.ui.title.clone()),
        opened_ms: crate::db::now_ms() as i64,
    });
    let inserted = state.extension_hosts.insert_if_current(host.clone(), generation)?;
    if !Arc::ptr_eq(&inserted, &host) {
        // 另一路抢先开了同一个窗口，聚焦它，不再建第二个。
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
        state.extension_windows.open(&extension_id);
        return Ok(window_info(&inserted));
    }

    let url = format!("extension-host.html?id={extension_id}");
    let builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::App(url.into()))
        .title(&tool.ui.title)
        .inner_size(tool.ui.width as f64, tool.ui.height as f64)
        .min_inner_size(tool.ui.min_width as f64, tool.ui.min_height as f64)
        .decorations(false)
        .resizable(true)
        .center();

    match builder.build() {
        Ok(window) => {
            // 构建期间 close_all 可能已经 drain 了宿主；窗口不能留在一个
            // 已经关闭的扩展上下文里。
            let still_current = state
                .extension_hosts
                .get_native(&label)
                .map(|current| Arc::ptr_eq(&current, &inserted))
                .unwrap_or(false);
            if !still_current {
                let _ = window.close();
                return fail("扩展上下文已切换，请重试。");
            }
            state.extension_windows.open(&extension_id);
            let _ = window.set_focus();
            Ok(window_info(&inserted))
        }
        Err(e) => {
            state.extension_hosts.remove_native(&label);
            state.extension_windows.close(&extension_id);
            notify_hosts(app);
            fail(format!("工具窗口打不开：{e}"))
        }
    }
}

fn open_embedded_host(
    app: &AppHandle,
    state: &AppState,
    session_id: String,
    extension_id: String,
    tool: ToolUi,
    generation: u64,
) -> Result<EmbeddedProcessInfo> {
    if let Some(existing) = state.extension_hosts.find_by_extension(&extension_id) {
        if existing.host != UiHost::Embedded {
            return fail(mode_mismatch_message());
        }
        return Ok(process_info(&existing));
    }

    let process_id = format!("{PROCESS_PREFIX}{}", crate::db::new_id());
    let host = Arc::new(HostWindow {
        label: label_for(&extension_id),
        session_id,
        extension_id: extension_id.clone(),
        package: tool.package,
        entry: tool.entry,
        host: UiHost::Embedded,
        process_id: Some(process_id),
        owner_label: MAIN_LABEL.to_string(),
        title: Mutex::new(tool.ui.title.clone()),
        opened_ms: crate::db::now_ms() as i64,
    });
    let inserted = state.extension_hosts.insert_if_current(host.clone(), generation)?;
    if !Arc::ptr_eq(&inserted, &host) {
        // 并发打开：返回已经存在的那个进程。
        if inserted.host != UiHost::Embedded {
            return fail(mode_mismatch_message());
        }
        return Ok(process_info(&inserted));
    }

    state.extension_windows.open(&extension_id);
    notify_hosts(app);
    Ok(process_info(&inserted))
}

/// 旧入口：只允许开独立窗口形态（兼容现有调用方）。
#[tauri::command]
pub async fn open_extension_window(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    session_id: String,
    extension_id: String,
) -> Result<ExtensionWindowInfo> {
    require_main_webview(&webview)?;
    let generation = state.extension_hosts.generation();
    let tool = resolve_tool_ui(&state, &session_id, &extension_id)?;
    if tool.ui.host != UiHost::Window {
        return fail("这个工具是内嵌形态，不能开独立窗口。");
    }
    open_window_host(&app, &state, session_id, extension_id, tool, generation)
}

/// 统一打开入口：形态由清单决定，调用方不能选。
#[tauri::command]
pub async fn open_extension_tool(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    session_id: String,
    extension_id: String,
) -> Result<OpenToolResult> {
    require_main_webview(&webview)?;
    let generation = state.extension_hosts.generation();
    let tool = resolve_tool_ui(&state, &session_id, &extension_id)?;
    match tool.ui.host {
        UiHost::Window => Ok(OpenToolResult::Window {
            info: open_window_host(&app, &state, session_id, extension_id, tool, generation)?,
        }),
        UiHost::Embedded => Ok(OpenToolResult::Embedded {
            process: open_embedded_host(&app, &state, session_id, extension_id, tool, generation)?,
        }),
    }
}

/// 内置浏览器专用：标题栏「操作文档」和回复正文里的链接共用（深度AI 关着也能用）。
///
/// 只认安装目录里的内置浏览器——宿主画的界面、零动作、零能力；说明书和正文链接
/// 都是 Kivai 自己的内容，不该被深度AI 开关挡住。不是给别的扩展开的绕行入口。
#[tauri::command]
pub async fn open_manual_browser(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<EmbeddedProcessInfo> {
    require_main_webview(&webview)?;
    let generation = state.extension_hosts.generation();
    let tool = resolve_tool_ui_with(&state, &session_id, "kivai_browser", false)?;
    if tool.ui.host != UiHost::Embedded
        || !tool.ui.mode.is_host_drawn()
        || !tool.package.built_in
    {
        return fail("找不到内置浏览器，打不开这个地址。");
    }
    open_embedded_host(
        &app,
        &state,
        session_id,
        "kivai_browser".to_string(),
        tool,
        generation,
    )
}

/// 主窗口 reload 后用来恢复侧栏进程列表。
#[tauri::command]
pub async fn list_embedded_processes(
    webview: Webview,
    state: State<'_, AppState>,
) -> Result<Vec<EmbeddedProcessInfo>> {
    require_main_webview(&webview)?;
    Ok(state
        .extension_hosts
        .list_embedded(MAIN_LABEL)
        .iter()
        .map(|host| process_info(host))
        .collect())
}

#[tauri::command]
pub async fn close_embedded_process(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
) -> Result<()> {
    require_main_webview(&webview)?;
    let host = require_embedded_main(&state, &process_id)?;
    state.extension_ui_pending.clear_host(host.key());
    state.extension_hosts.remove_embedded(&process_id);
    state.extension_windows.close(&host.extension_id);
    // 进程没了，它名下的 shell 也得跟着走——不然侧栏里的「终端」关了，
    // 里面那些 PowerShell 还在后台跑着，用户下一次打开会发现多了一堆没主的进程。
    crate::terminal::close_process_terminals(&state, &process_id);
    // 浏览器同理：标签页的 webview 是原生子视图，不随主 webview 的 DOM 卸载，
    // 必须在这里逐个销毁。
    crate::browser::close_process_browser(&state, &process_id);
    notify_hosts(&app);
    Ok(())
}

#[tauri::command]
pub async fn embedded_process_set_title(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    title: String,
) -> Result<String> {
    require_main_webview(&webview)?;
    let host = require_embedded_main(&state, &process_id)?;
    let title = validate_title(title)?;
    match host.title.lock() {
        Ok(mut current) => *current = title.clone(),
        Err(poisoned) => *poisoned.into_inner() = title.clone(),
    }
    Ok(title)
}

/// 宿主页加载后问一次自己是谁。只服务独立窗口宿主。
#[tauri::command]
pub async fn extension_window_info(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<ExtensionWindowInfo> {
    let host = state
        .extension_hosts
        .get_native(window.label())
        .ok_or_else(|| crate::error::KivaiError::Msg("这个窗口不是工具窗口。".into()))?;
    Ok(window_info(&host))
}

/// 关掉当前工具窗口。只服务独立窗口宿主，任何情况下都不关调用者之外的东西。
#[tauri::command]
pub async fn extension_window_close(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<()> {
    let label = window.label().to_string();
    let host = state
        .extension_hosts
        .get_native(&label)
        .ok_or_else(|| crate::error::KivaiError::Msg("这个窗口不是工具窗口。".into()))?;
    state.extension_ui_pending.clear_host(host.key());
    state.extension_hosts.remove_native(&label);
    state.extension_windows.close(&host.extension_id);
    if let Some(w) = app.get_webview_window(&label) {
        let _ = w.close();
    } else {
        let _ = window.close();
    }
    notify_hosts(&app);
    Ok(())
}

/// 改当前工具窗口的标题。只影响自己的标题栏。
#[tauri::command]
pub async fn extension_window_set_title(
    window: WebviewWindow,
    state: State<'_, AppState>,
    title: String,
) -> Result<String> {
    let _host = state
        .extension_hosts
        .get_native(window.label())
        .ok_or_else(|| crate::error::KivaiError::Msg("这个窗口不是工具窗口。".into()))?;
    let title = validate_title(title)?;
    window
        .set_title(&title)
        .map_err(|e| crate::error::KivaiError::Msg(format!("改标题失败：{e}")))?;
    Ok(title)
}

#[tauri::command]
pub async fn extension_window_minimize(window: WebviewWindow) -> Result<()> {
    window
        .minimize()
        .map_err(|e| crate::error::KivaiError::Msg(format!("最小化失败：{e}")))
}

#[tauri::command]
pub async fn extension_window_start_drag(window: WebviewWindow) -> Result<()> {
    window
        .start_dragging()
        .map_err(|e| crate::error::KivaiError::Msg(format!("拖动失败：{e}")))
}

/// 工具窗口把页面里的组合键转给主窗口。
///
/// 工具页面在独立 webview（或主窗口里的沙箱 iframe）中，keydown 到不了主窗口；
/// bridge 脚本把候选组合按 `Ctrl+Shift+E` 的形状发到宿主页，宿主页再调这里。
/// 命令只做格式校验和转发，执行与否由主窗口按当前快捷键表决定——工具页面
/// 无法借此触发表外的动作。
#[tauri::command]
pub async fn extension_shortcut_forward(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    binding: String,
) -> Result<()> {
    let _host = state
        .extension_hosts
        .get_native(window.label())
        .ok_or_else(|| crate::error::KivaiError::Msg("这个窗口不是工具窗口。".into()))?;
    if !valid_shortcut_binding(&binding) {
        return Err(crate::error::KivaiError::Msg("快捷键格式不对。".into()));
    }
    let _ = app.emit_to(MAIN_LABEL, "shortcut:forward", binding);
    Ok(())
}

/// 只收归一化后的键位形状（`Ctrl+Shift+E` / `F1`）：ASCII 可见字符、长度有限。
/// 主窗口还会拿它对快捷键表，这里只挡明显的脏数据。
fn valid_shortcut_binding(binding: &str) -> bool {
    !binding.is_empty() && binding.len() <= 64 && binding.chars().all(|c| c.is_ascii_graphic())
}

// ─────────────────────────── UI 动作 ───────────────────────────

/// UI 场景最多带回几张图、一共多大。截图/读图走这条，图直接进 iframe，
/// 不进对话历史。
const MAX_UI_IMAGES: usize = 4;
const MAX_UI_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// UI 一次调用带进来的参数上限。和清单动作的 `args` 同量级，防止有人把
/// 一整个文件塞进 `kivai.native`。
const MAX_UI_CALL_ARGS: usize = 1024 * 1024;

/// 收集型图片落点：工具产出的图转成 data URL，随本次调用回给 iframe。
struct UiImages {
    inner: Mutex<UiImagesInner>,
}

#[derive(Default)]
struct UiImagesInner {
    images: Vec<UiImage>,
    bytes: usize,
}

impl UiImages {
    fn new() -> Self {
        Self {
            inner: Mutex::new(UiImagesInner::default()),
        }
    }

    fn take(&self) -> Vec<UiImage> {
        match self.inner.lock() {
            Ok(mut inner) => {
                inner.bytes = 0;
                std::mem::take(&mut inner.images)
            }
            Err(_) => Vec::new(),
        }
    }
}

impl ImageSink for UiImages {
    fn offer(&self, image: crate::capture::CapturedImage) -> std::result::Result<(), ToolFailure> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| ToolFailure::failed("图片收集表不可用，这次的图片没有交回界面。"))?;
        if inner.images.len() >= MAX_UI_IMAGES {
            return Err(ToolFailure::failed(format!(
                "这次调用最多带回 {MAX_UI_IMAGES} 张图片；多出来的没有交回界面。"
            )));
        }
        if inner.bytes + image.bytes.len() > MAX_UI_IMAGE_BYTES {
            return Err(ToolFailure::failed(
                "这次调用带回的图片一共超过 8MB，没有交回界面。",
            ));
        }
        inner.bytes += image.bytes.len();
        let data = base64::engine::general_purpose::STANDARD.encode(&image.bytes);
        inner.images.push(UiImage {
            mime: image.mime.to_string(),
            data_url: format!("data:{};base64,{data}", image.mime),
        });
        Ok(())
    }
}

fn backup_dir(state: &AppState) -> PathBuf {
    state
        .db_path
        .parent()
        .map(|d| d.join("backups"))
        .unwrap_or_default()
}

/// 从库里读这个包**当前**的授权集合。每次调用都重读：用户可能刚在管理器里
/// 撤销了一项，而 iframe 已经开到一半。
fn granted_of(state: &AppState, package: &Arc<ExtensionPackage>) -> Result<HashSet<Capability>> {
    state.with_db(|conn| super::capability::granted(conn, package))
}

fn build_tool(
    state: &AppState,
    package: Arc<ExtensionPackage>,
    action: ActionSpec,
) -> Result<ExtensionAction> {
    let granted = granted_of(state, &package)?;
    Ok(ExtensionAction::new(
        package,
        action,
        state.http.clone(),
        state.extension_windows.clone(),
        granted,
    ))
}

fn build_native_forward(
    state: &AppState,
    package: Arc<ExtensionPackage>,
    tool: String,
    args: Value,
) -> Result<ExtensionAction> {
    let granted = granted_of(state, &package)?;
    Ok(ExtensionAction::native_forward(
        package,
        tool,
        args,
        state.http.clone(),
        state.extension_windows.clone(),
        granted,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_run_forward(
    state: &AppState,
    package: Arc<ExtensionPackage>,
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
    mode: RunMode,
) -> Result<ExtensionAction> {
    let granted = granted_of(state, &package)?;
    Ok(ExtensionAction::run_forward(
        package,
        program,
        args,
        cwd,
        mode,
        state.http.clone(),
        state.extension_windows.clone(),
        granted,
    ))
}

/// UI 调用统一的门禁：**只看深度AI 开关**。
///
/// 工作目录是数据边界，不在这里挡——它只决定那些真正读写文件/跑程序的动作能不能
/// 执行，判据在工具层（`ToolCtx::ws()`），报错里会点名缺的是工作目录。
fn deep_access(state: &AppState, session_id: &str) -> Result<Access> {
    // 未分组会话的 `gate::check` 只看工作目录（工作目录是基础功能），不会因为
    // 总开关关着返回 `Off`。扩展属于深度AI，所以这里必须单独问一次总开关。
    if !state.with_db(|conn| Ok(crate::deep::enabled(conn)))? {
        return fail("扩展跟着深度AI 走：先在「设置 → 深度设置」里打开深度AI。");
    }
    let access = state.with_db(|conn| gate::check(conn, Some(session_id)))?;
    if let Some(hint) = deep_switch_hint(&access) {
        return fail(hint);
    }
    Ok(access)
}

/// 扩展唯一的开关判据。`Off` 之外都放行，工作目录不参与。
fn deep_switch_hint(access: &Access) -> Option<&'static str> {
    match access {
        Access::Off => Some(
            "项目会话的扩展跟着深度AI 走：先在「设置 → 深度设置」里打开深度AI。",
        ),
        _ => None,
    }
}

fn ui_action_result(
    status: &'static str,
    token: Option<String>,
    message: Option<String>,
    ask: Option<crate::tools::confirm::Ask>,
) -> UiCallResult {
    let (summary, preview, existing) = match ask {
        Some(a) => (Some(a.summary), Some(a.preview), a.existing),
        None => (None, None, None),
    };
    UiCallResult {
        status,
        token,
        message,
        summary,
        preview,
        existing,
        images: Vec::new(),
    }
}

/// 把待确认的调用登记进表，回一个 `confirm` 结果。
fn pending_result(
    state: &AppState,
    host: &Arc<HostWindow>,
    kind: PendingKind,
    ask: crate::tools::confirm::Ask,
) -> Result<UiCallResult> {
    let pending = PendingUiAction {
        host_key: host.key().to_string(),
        session_id: host.session_id.clone(),
        extension_id: host.extension_id.clone(),
        package: host.package.clone(),
        kind,
        created_ms: now_ms(),
    };
    let token = state
        .extension_ui_pending
        .insert(pending)
        .ok_or_else(|| crate::error::KivaiError::Msg("确认表忙不过来，请重试。".into()))?;
    Ok(ui_action_result("confirm", Some(token), None, Some(ask)))
}

fn tool_failure(error: ToolFailure) -> crate::error::KivaiError {
    crate::error::KivaiError::Msg(error.to_string())
}

/// 转发 `kivai_launch_app` 才需要扫应用名单；其他原生工具不付这个代价。
fn needs_app_scan(tool: &str) -> bool {
    tool == "kivai_launch_app"
}

/// 参数只允许对象，且总大小有上限。
fn checked_args(args: Option<Value>) -> Result<Value> {
    let args = args.unwrap_or_else(|| Value::Object(Default::default()));
    if !args.is_object() {
        return fail("扩展界面传给原生工具的参数必须是一个对象。");
    }
    match serde_json::to_vec(&args) {
        Ok(bytes) if bytes.len() > MAX_UI_CALL_ARGS => {
            fail("扩展界面传给原生工具的参数太大，这次调用没有执行。")
        }
        Ok(_) => Ok(args),
        Err(_) => fail("扩展界面传的参数不是合法的 JSON。"),
    }
}

/// `kivai.run` 的 `options`：只认 `cwd` 和 `mode`，多一个键就拒绝
/// （逐字段构造，不展开 iframe 传来的对象）。
fn parse_run_options(options: Option<Value>) -> Result<(Option<String>, RunMode)> {
    let mut cwd = None;
    let mut mode = RunMode::Capture;
    match options {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, value) in &map {
                match key.as_str() {
                    "cwd" => {
                        let Some(text) = value.as_str() else {
                            return fail("kivai.run 的 cwd 必须是字符串。");
                        };
                        if text.chars().any(char::is_control) {
                            return fail("kivai.run 的 cwd 里有控制字符。");
                        }
                        cwd = Some(text.to_string());
                    }
                    "mode" => {
                        mode = match value.as_str() {
                            Some("capture") => RunMode::Capture,
                            Some("detach") => RunMode::Detach,
                            _ => return fail("kivai.run 的 mode 只能是 capture 或 detach。"),
                        };
                    }
                    other => {
                        return fail(format!(
                            "kivai.run 的 options 只接受 cwd 和 mode，收到「{other}」。"
                        ));
                    }
                }
            }
        }
        Some(_) => return fail("kivai.run 的 options 必须是一个对象。"),
    }
    Ok((cwd, mode))
}

/// UI 调一次本包声明的动作。
///
/// 三种动作（清单动作 / `kivai.native` / `kivai.run`）走同一条路：
/// `tool.gate` 说直接执行就执行；说要问就登记待确认，回 `confirm` + token，
/// 用户点允许后调 [`extension_ui_confirm`]。是否需要确认由工具自己的判据决定，
/// 这里不再单独看 `needs_confirmation`——判据只留一处。
#[tauri::command]
pub async fn extension_ui_action(
    webview: Webview,
    state: State<'_, AppState>,
    action_id: String,
    input: Option<Value>,
    process_id: Option<String>,
) -> Result<UiCallResult> {
    let host = resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id.as_deref(),
    )?;
    if !manifest::valid_action_id(&action_id) {
        return fail("动作 id 不合法。");
    }
    let action = host
        .package
        .action(&action_id)
        .cloned()
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("扩展没有声明动作「{action_id}」。")))?;
    if !action.expose.allows_ui() {
        return fail("这个动作只给模型用，扩展界面不能调用。");
    }

    let access = deep_access(&state, &host.session_id)?;

    let input = input.unwrap_or_else(|| Value::Object(Default::default()));
    let tool = build_tool(&state, host.package.clone(), action.clone())?;
    let apps = match &action.exec {
        manifest::Exec::Native { tool, .. } if needs_app_scan(tool) => {
            crate::deep::commands::scan_apps(&access).await
        }
        _ => Vec::new(),
    };
    let images = UiImages::new();
    let cancel = CancellationToken::new();
    let backups = backup_dir(&state);
    let ctx = ToolCtx {
        // 工作目录可能没有：窗口照开、不碰文件的动作照跑；真正读写文件/跑程序的
        // 动作会在自己的 `ctx.ws()` 那一步被拒，报错会点名缺的是工作目录。
        workspace: access.workspace(),
        // 扩展 UI 转发是用户自己点出来的，不是模型的一轮任务；沿用默认档，
        // 仍然按工作目录和确认框走。AI 那一轮的权限由 `agent::run_tool` 判。
        mode: crate::permission::PermissionMode::Default,
        cancel,
        backup_dir: &backups,
        apps: &apps,
        outputs: None,
        // 扩展 UI 转发不是模型的一轮任务，没有计划可改。
        plan: None,
        relay: None,
        images: &images,
        // 扩展 UI 转发不是模型的一轮任务，没有媒体生成这条通道。
        media: None,
        // 扩展 UI 转发拿不到用户浏览器页面：这条路不是「用户直接要求模型看」。
        page: None,
        // 浏览器控制只属于完全权限的用户轮次，扩展 UI 转发没有这条通道。
        browser: None,
        // 扩展 UI 转发不是模型的一轮任务：它不会去调用 `kivai_load`。
        catalog: None,
        // 扩展 UI 转发不是模型的一轮任务：它没有后台命令通道。
        background_tasks: None,
        diffs: None,
        read_state: None,
        attachments: None,
        ocr: None,
        audio_asr: None,
    };

    match tool.gate(&input, &ctx).map_err(tool_failure)? {
        Gate::Pass => {}
        Gate::Ask(ask) => {
            return pending_result(
                &state,
                &host,
                PendingKind::Extension { action, input },
                ask,
            );
        }
    }

    let message = tool.run(&input, &ctx).await.map_err(tool_failure)?;
    Ok(UiCallResult::done_with(message, images.take()))
}

/// UI 调 `kivai.native(tool, args)`：转发给原生工具。
///
/// 能力、工作目录、路径边界、白名单、输出上限全部由原生工具自己判——这里
/// 只是把参数原样交过去，并在需要确认时走同一张待确认表。
#[tauri::command]
pub async fn extension_ui_native(
    webview: Webview,
    state: State<'_, AppState>,
    tool: String,
    args: Option<Value>,
    process_id: Option<String>,
) -> Result<UiCallResult> {
    let host = resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id.as_deref(),
    )?;
    let args = checked_args(args)?;
    let access = deep_access(&state, &host.session_id)?;

    let forward = build_native_forward(&state, host.package.clone(), tool.clone(), args.clone())?;
    let apps = if needs_app_scan(&tool) {
        crate::deep::commands::scan_apps(&access).await
    } else {
        Vec::new()
    };
    let images = UiImages::new();
    let cancel = CancellationToken::new();
    let backups = backup_dir(&state);
    let ctx = ToolCtx {
        // 工作目录可能没有：窗口照开、不碰文件的动作照跑；真正读写文件/跑程序的
        // 动作会在自己的 `ctx.ws()` 那一步被拒，报错会点名缺的是工作目录。
        workspace: access.workspace(),
        // 扩展 UI 转发是用户自己点出来的，不是模型的一轮任务；沿用默认档，
        // 仍然按工作目录和确认框走。AI 那一轮的权限由 `agent::run_tool` 判。
        mode: crate::permission::PermissionMode::Default,
        cancel,
        backup_dir: &backups,
        apps: &apps,
        outputs: None,
        // 扩展 UI 转发不是模型的一轮任务，没有计划可改。
        plan: None,
        relay: None,
        images: &images,
        // 扩展 UI 转发不是模型的一轮任务，没有媒体生成这条通道。
        media: None,
        // 扩展 UI 转发拿不到用户浏览器页面：这条路不是「用户直接要求模型看」。
        page: None,
        // 浏览器控制只属于完全权限的用户轮次，扩展 UI 转发没有这条通道。
        browser: None,
        // 扩展 UI 转发不是模型的一轮任务：它不会去调用 `kivai_load`。
        catalog: None,
        // 扩展 UI 转发不是模型的一轮任务：它没有后台命令通道。
        background_tasks: None,
        diffs: None,
        read_state: None,
        attachments: None,
        ocr: None,
        audio_asr: None,
    };

    // 临时动作的入参已经展开在 `Exec::Native.args` 里，这里传 `Null`。
    match forward.gate(&Value::Null, &ctx).map_err(tool_failure)? {
        Gate::Pass => {}
        Gate::Ask(ask) => {
            return pending_result(&state, &host, PendingKind::Native { tool, args }, ask);
        }
    }

    let message = forward
        .run(&Value::Null, &ctx)
        .await
        .map_err(tool_failure)?;
    Ok(UiCallResult::done_with(message, images.take()))
}

/// UI 调 `kivai.run(program, args, options)`：运行一个程序。
#[tauri::command]
pub async fn extension_ui_run(
    webview: Webview,
    state: State<'_, AppState>,
    program: String,
    args: Option<Vec<String>>,
    options: Option<Value>,
    process_id: Option<String>,
) -> Result<UiCallResult> {
    let host = resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id.as_deref(),
    )?;
    let program = program.trim().to_string();
    if program.is_empty() {
        return fail("kivai.run 的程序名是空的。");
    }
    if program.chars().any(char::is_control) {
        return fail("kivai.run 的程序名里有控制字符。");
    }
    let args = args.unwrap_or_default();
    if args.len() > MAX_RUN_ARGS {
        return fail(format!(
            "kivai.run 最多 {MAX_RUN_ARGS} 个参数，这次有 {} 个。",
            args.len()
        ));
    }
    let (cwd, mode) = parse_run_options(options)?;

    let access = deep_access(&state, &host.session_id)?;

    let forward = build_run_forward(
        &state,
        host.package.clone(),
        program.clone(),
        args.clone(),
        cwd.clone(),
        mode,
    )?;
    let images = UiImages::new();
    let cancel = CancellationToken::new();
    let backups = backup_dir(&state);
    let ctx = ToolCtx {
        // 工作目录可能没有：窗口照开、不碰文件的动作照跑；真正读写文件/跑程序的
        // 动作会在自己的 `ctx.ws()` 那一步被拒，报错会点名缺的是工作目录。
        workspace: access.workspace(),
        // 扩展 UI 转发是用户自己点出来的，不是模型的一轮任务；沿用默认档，
        // 仍然按工作目录和确认框走。AI 那一轮的权限由 `agent::run_tool` 判。
        mode: crate::permission::PermissionMode::Default,
        cancel,
        backup_dir: &backups,
        apps: &[],
        outputs: None,
        // 扩展 UI 转发不是模型的一轮任务，没有计划可改。
        plan: None,
        relay: None,
        images: &images,
        // 扩展 UI 转发不是模型的一轮任务，没有媒体生成这条通道。
        media: None,
        // 扩展 UI 转发拿不到用户浏览器页面：这条路不是「用户直接要求模型看」。
        page: None,
        // 浏览器控制只属于完全权限的用户轮次，扩展 UI 转发没有这条通道。
        browser: None,
        // 扩展 UI 转发不是模型的一轮任务：它不会去调用 `kivai_load`。
        catalog: None,
        // 扩展 UI 转发不是模型的一轮任务：它没有后台命令通道。
        background_tasks: None,
        diffs: None,
        read_state: None,
        attachments: None,
        ocr: None,
        audio_asr: None,
    };

    match forward.gate(&Value::Null, &ctx).map_err(tool_failure)? {
        Gate::Pass => {}
        Gate::Ask(ask) => {
            return pending_result(
                &state,
                &host,
                PendingKind::Run {
                    program,
                    args,
                    cwd,
                    mode,
                },
                ask,
            );
        }
    }

    let message = forward
        .run(&Value::Null, &ctx)
        .await
        .map_err(tool_failure)?;
    Ok(UiCallResult::done_with(message, images.take()))
}

/// 用户对 UI 调用点了允许/拒绝。
#[tauri::command]
pub async fn extension_ui_confirm(
    webview: Webview,
    state: State<'_, AppState>,
    token: String,
    allow: bool,
    process_id: Option<String>,
) -> Result<UiCallResult> {
    let host = resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id.as_deref(),
    )?;
    let pending = state
        .extension_ui_pending
        .take_for(&token, host.key())
        .ok_or_else(|| crate::error::KivaiError::Msg("这次确认已经过期或已经用过了。".into()))?;
    if !allow {
        return Ok(UiCallResult::denied("用户拒绝了这次扩展动作。"));
    }
    if pending.package.id() != pending.extension_id {
        return fail("扩展包状态不一致，动作没有执行。");
    }
    // 用户看确认框的这几秒里，深度AI 可能被关掉、工作目录可能被改。执行前
    // 重新过一遍门禁——判据仍然只有 gate::check 一处。
    let access = deep_access(&state, &pending.session_id)?;

    let package = pending.package.clone();
    let (tool, input, scan_apps) = match pending.kind {
        PendingKind::Extension { action, input } => {
            let scan = matches!(
                &action.exec,
                manifest::Exec::Native { tool, .. } if needs_app_scan(tool)
            );
            (build_tool(&state, package, action)?, input, scan)
        }
        PendingKind::Native { tool, args } => {
            let scan = needs_app_scan(&tool);
            (
                build_native_forward(&state, package, tool, args)?,
                Value::Null,
                scan,
            )
        }
        PendingKind::Run {
            program,
            args,
            cwd,
            mode,
        } => (
            build_run_forward(&state, package, program, args, cwd, mode)?,
            Value::Null,
            false,
        ),
    };
    let apps = if scan_apps {
        crate::deep::commands::scan_apps(&access).await
    } else {
        Vec::new()
    };
    let images = UiImages::new();
    let cancel = CancellationToken::new();
    let backups = backup_dir(&state);
    let ctx = ToolCtx {
        // 工作目录可能没有：窗口照开、不碰文件的动作照跑；真正读写文件/跑程序的
        // 动作会在自己的 `ctx.ws()` 那一步被拒，报错会点名缺的是工作目录。
        workspace: access.workspace(),
        // 扩展 UI 转发是用户自己点出来的，不是模型的一轮任务；沿用默认档，
        // 仍然按工作目录和确认框走。AI 那一轮的权限由 `agent::run_tool` 判。
        mode: crate::permission::PermissionMode::Default,
        cancel,
        backup_dir: &backups,
        apps: &apps,
        outputs: None,
        // 扩展 UI 转发不是模型的一轮任务，没有计划可改。
        plan: None,
        relay: None,
        images: &images,
        // 扩展 UI 转发不是模型的一轮任务，没有媒体生成这条通道。
        media: None,
        // 扩展 UI 转发拿不到用户浏览器页面：这条路不是「用户直接要求模型看」。
        page: None,
        // 浏览器控制只属于完全权限的用户轮次，扩展 UI 转发没有这条通道。
        browser: None,
        // 扩展 UI 转发不是模型的一轮任务：它不会去调用 `kivai_load`。
        catalog: None,
        // 扩展 UI 转发不是模型的一轮任务：它没有后台命令通道。
        background_tasks: None,
        diffs: None,
        read_state: None,
        attachments: None,
        ocr: None,
        audio_asr: None,
    };
    let message = tool.run(&input, &ctx).await.map_err(tool_failure)?;
    Ok(UiCallResult::done_with(message, images.take()))
}

// ─────────────────────────── 自定义协议 ───────────────────────────

/// Tauri 自定义协议入口。注册在 `lib.rs`。
pub fn serve<R: Runtime>(
    ctx: UriSchemeContext<'_, R>,
    request: tauri::http::Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    match serve_inner(&ctx, &request) {
        Ok(response) => response,
        Err((status, message)) => text_response(status, &message),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum UiPath<'a> {
    /// 独立窗口：`/<extensionId>/<rest>`
    Native {
        extension_id: &'a str,
        rest: &'a str,
    },
    /// 主窗口内嵌：`/<processId>/<extensionId>/<rest>`
    Embedded {
        process_id: &'a str,
        extension_id: &'a str,
        rest: &'a str,
    },
}

fn parse_ui_path<'a>(
    caller_label: &str,
    raw_path: &'a str,
) -> std::result::Result<UiPath<'a>, (StatusCode, String)> {
    let rel = raw_path
        .strip_prefix('/')
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "路径不合法".into()))?;
    let (first, rest) = rel.split_once('/').unwrap_or((rel, ""));
    if first.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "路径不合法".into()));
    }
    if first.starts_with(PROCESS_PREFIX) {
        if caller_label != MAIN_LABEL {
            return Err((StatusCode::FORBIDDEN, "内嵌工具只能从主窗口访问".into()));
        }
        let (extension_id, rest) = rest.split_once('/').unwrap_or((rest, ""));
        if extension_id.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "路径不合法".into()));
        }
        return Ok(UiPath::Embedded {
            process_id: first,
            extension_id,
            rest,
        });
    }
    if caller_label == MAIN_LABEL {
        // 主窗口没有 native 宿主，裸扩展 id 一律不服务。
        return Err((StatusCode::NOT_FOUND, "没有这个扩展窗口".into()));
    }
    Ok(UiPath::Native {
        extension_id: first,
        rest,
    })
}

fn serve_inner<R: Runtime>(
    ctx: &UriSchemeContext<'_, R>,
    request: &tauri::http::Request<Vec<u8>>,
) -> std::result::Result<Response<Vec<u8>>, (StatusCode, String)> {
    let label = ctx.webview_label();
    let state = ctx
        .app_handle()
        .try_state::<AppState>()
        .ok_or_else(|| (StatusCode::SERVICE_UNAVAILABLE, "状态还没准备好".into()))?;

    let raw_path = percent_decode(request.uri().path());
    let (host, rel) = match parse_ui_path(label, &raw_path)? {
        UiPath::Native {
            extension_id,
            rest,
        } => {
            let host = state
                .extension_hosts
                .get_native(label)
                .ok_or_else(|| (StatusCode::NOT_FOUND, "没有这个扩展窗口".into()))?;
            if extension_id != host.extension_id {
                return Err((StatusCode::FORBIDDEN, "扩展 id 和窗口不一致".into()));
            }
            let rel = if rest.is_empty() {
                host.entry.clone()
            } else {
                rest.to_string()
            };
            (host, rel)
        }
        UiPath::Embedded {
            process_id,
            extension_id,
            rest,
        } => {
            let host = state
                .extension_hosts
                .get_embedded(process_id)
                .ok_or_else(|| (StatusCode::NOT_FOUND, "没有这个工具进程".into()))?;
            if host.owner_label != MAIN_LABEL {
                return Err((StatusCode::FORBIDDEN, "这个工具进程不属于主窗口".into()));
            }
            if extension_id != host.extension_id {
                return Err((StatusCode::FORBIDDEN, "扩展 id 和进程不一致".into()));
            }
            let rel = if rest.is_empty() {
                host.entry.clone()
            } else {
                rest.to_string()
            };
            (host, rel)
        }
    };

    let rel_path = safe_relative(&rel)
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "路径不合法".into()))?;

    // 内置包和用户包一样，界面就是包目录里的 `ui/` 文件。
    let include_mcp = host.package.has_capability(Capability::McpManage);
    let root = host
        .package
        .root
        .join("ui")
        .canonicalize()
        .map_err(|_| (StatusCode::NOT_FOUND, "ui 目录不存在".into()))?;
    let target = root.join(&rel_path);
    let target = target
        .canonicalize()
        .map_err(|_| (StatusCode::NOT_FOUND, "文件不存在".into()))?;
    if !inside(&target, &root) {
        return Err((StatusCode::FORBIDDEN, "路径越界".into()));
    }
    let meta = std::fs::metadata(&target)
        .map_err(|_| (StatusCode::NOT_FOUND, "读不到文件".into()))?;
    if !meta.is_file() {
        return Err((StatusCode::NOT_FOUND, "不是文件".into()));
    }
    if meta.len() > MAX_UI_FILE {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "文件太大".into()));
    }
    let mut bytes = std::fs::read(&target)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "读文件失败".into()))?;
    let mime = mime_for(&target);

    if mime == "text/html" {
        bytes = inject_bridge(bytes, include_mcp)?;
    }

    ui_file_response(bytes, mime)
}

/// UI 文件的统一响应头。
///
/// `Access-Control-Allow-Origin: *` 是给 `<script type="module">` 用的：扩展页面在
/// `sandbox="allow-scripts"` 的 iframe 里，没有 `allow-same-origin`，origin 是 opaque，
/// module 请求带的是 `Origin: null`。回 `*` 才能放行；不带头时经典脚本照常工作，
/// 只有 module 会被浏览器拒掉。这里只放宽 CORS 判定，不动沙箱——加
/// `allow-same-origin` 会让所有扩展窗口共享同一份 web storage，是另一个问题。
fn ui_file_response(
    bytes: Vec<u8>,
    mime: &'static str,
) -> std::result::Result<Response<Vec<u8>>, (StatusCode, String)> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_SECURITY_POLICY, csp())
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(bytes)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "响应构造失败".into()))
}

fn csp() -> String {
    format!(
        "default-src 'none'; \
         script-src 'unsafe-inline' {origin}; \
         style-src 'unsafe-inline' {origin}; \
         img-src {origin} data: blob:; \
         font-src {origin} data:; \
         media-src {origin}; \
         connect-src 'none'; \
         object-src 'none'; \
         base-uri 'none'; \
         form-action 'none'; \
         frame-src 'none'",
        origin = EXT_ORIGIN
    )
}

fn text_response(status: StatusCode, message: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(message.as_bytes().to_vec())
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html",
        Some("js") | Some("mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    }
}

/// 百分号解码。只用于协议路径，拒绝非法 `%`。
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex(bytes[i + 1]);
            let lo = hex(bytes[i + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 把 URL 里的相对路径变成安全的包内相对路径。
fn safe_relative(input: &str) -> Option<PathBuf> {
    if input.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for part in input.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        if part.contains('\\') || part.contains('\0') || part.contains(':') {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

/// 把包内图标读成前端直接能用的 data URL。
///
/// 只认清单校验过的相对路径，还会再 canonicalize 一次确认没有靠符号链接跑出
/// 包目录。任何一步失败都返回 `None`，由界面回退默认图标——图标不是扩展能否
/// 加载的条件，坏一个图标不应该让整个包消失。
fn icon_data_url(package: &ExtensionPackage) -> Option<String> {
    let icon = package.manifest.icon.as_deref()?.trim();
    if icon.is_empty() {
        return None;
    }
    let root = std::fs::canonicalize(&package.root).ok()?;
    let target = std::fs::canonicalize(root.join(icon)).ok()?;
    if !inside(&target, &root) {
        return None;
    }
    let meta = std::fs::metadata(&target).ok()?;
    if !meta.is_file() || meta.len() > MAX_ICON_FILE {
        return None;
    }
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let mime = match ext.as_deref() {
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => return None,
    };
    let bytes = std::fs::read(&target).ok()?;
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

fn inside(path: &Path, root: &Path) -> bool {
    let p = normalize(path);
    let r = normalize(root);
    p == r || p.starts_with(&format!("{r}/")) || p.starts_with(&format!("{r}\\"))
}

fn normalize(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    #[cfg(windows)]
    {
        s.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn encode_path(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 往 HTML 的 `<head>` 里塞 bridge。扩展自己的 CSP 在这里不生效：响应头才是
/// 浏览器认的那一份。
fn inject_bridge(
    bytes: Vec<u8>,
    include_mcp: bool,
) -> std::result::Result<Vec<u8>, (StatusCode, String)> {
    let html = String::from_utf8(bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, "ui 入口必须是 UTF-8 HTML".into()))?;
    let script = format!("<script>{}</script>", bridge_script(include_mcp));
    let lower = html.to_ascii_lowercase();
    let out = if let Some(pos) = lower.find("<head") {
        if let Some(end) = lower[pos..].find('>') {
            let at = pos + end + 1;
            let mut s = String::with_capacity(html.len() + script.len());
            s.push_str(&html[..at]);
            s.push_str(&script);
            s.push_str(&html[at..]);
            s
        } else {
            format!("{script}{html}")
        }
    } else {
        format!("{script}{html}")
    };
    Ok(out.into_bytes())
}

/// 声明了 `mcp.manage` 的工具窗口才有的那组方法。内置配置工具和用户自己写的
/// 管理工具走同一项能力；其它扩展界面连名字都看不到。宿主页的 `dispatch` 也会
/// 再挡一次；真正的边界在后端按窗口所属包的清单校验。
const MCP_BRIDGE: &str = r#",
    mcp: Object.freeze({
      read: function() { return call("mcpConfigRead", {}); },
      save: function(input) { return call("mcpServerSave", {input: input}); },
      remove: function(name, removeAllow) {
        return call("mcpServerDelete", {name: String(name), removeAllow: !!removeAllow});
      },
      setEnabled: function(name, enabled) {
        return call("mcpServerSetEnabled", {name: String(name), enabled: !!enabled});
      },
      test: function(input) { return call("mcpServerTest", {input: input}); },
      allowRemove: function(rule) { return call("mcpAllowRemove", {rule: String(rule)}); },
      openConfig: function() { return call("mcpConfigOpen", {}); },
      localEnvSave: function(serverName, env) {
        return call("mcpLocalEnvSave", {
          serverName: String(serverName),
          env: Array.isArray(env) ? env : []
        });
      },
      pluginTest: function(serverName) {
        return call("mcpPluginTest", {serverName: String(serverName)});
      },
      pluginConfigOpen: function(serverName) {
        return call("mcpPluginConfigOpen", {serverName: String(serverName)});
      },
      relayInfo: function() { return call("relayInfo", {}); },
      relayDirOpen: function() { return call("relayDirOpen", {}); }
    })"#;

/// 每个工具页面都有的外观桥。
///
/// 2026-11-06 起不按清单能力裁剪、也不要用户授权：它只能改主窗口的背景/字体/
/// 透明度，碰不到文案、按钮、布局和 DOM。后端仍按调用窗口解析所属包（只能由
/// 工具窗口调，且只能管自己应用的那一份）。
const APPEARANCE_BRIDGE: &str = r#",
    appearance: Object.freeze({
      get: function() { return call("appearanceGet", {}); },
      uploadBackground: function(dataUrl) {
        return call("appearanceUpload", {dataUrl: String(dataUrl)});
      },
      removeBackground: function() { return call("appearanceRemoveBackground", {}); },
      apply: function(settings) {
        var input = settings && typeof settings === "object" ? settings : {};
        return call("appearanceApply", {settings: input});
      },
      preview: function(settings) {
        var input = settings && typeof settings === "object" ? settings : null;
        return call("appearancePreview", {settings: input});
      },
      reset: function() { return call("appearanceReset", {}); }
    })"#;

/// 注入到扩展 iframe 里的 bridge。只认 `parent`，只发固定几种消息。
///
/// `include_mcp` 只对声明了 `mcp.manage` 的工具窗口为真。`theme` 和
/// `appearance` 不设能力门槛：前者只收宿主推来的颜色和透明度，后者只改主窗口
/// 的观感，都不能反过来要任何功能能力。
fn bridge_script(include_mcp: bool) -> String {
    let template = r#"(function(){
  if (window.parent === window) return;
  var seq = 0, pending = new Map();
  function call(method, params) {
    return new Promise(function(resolve, reject) {
      var id = ++seq;
      pending.set(id, {resolve: resolve, reject: reject});
      window.parent.postMessage({__kivaiBridge: 1, id: id, method: method, params: params}, "*");
    });
  }
  // 主题由宿主 postMessage 推进来（主窗口的 CSS 变量过不了 iframe 边界）。
  // 收到后直接写本页的 <html>，页面自己的 CSS 就能用 --kivai-*；同时派发
  // `kivai-theme-change`，并让 `kivai.theme.subscribe` 的订阅者拿到快照。
  var themeState = null, themeSubs = [];
  function applyTheme(t) {
    if (!t || typeof t !== "object") return;
    var root = document.documentElement;
    themeState = t;
    var vars = t.vars;
    if (root && vars && typeof vars === "object") {
      for (var k in vars) {
        if (Object.prototype.hasOwnProperty.call(vars, k) && typeof vars[k] === "string") {
          root.style.setProperty(k, vars[k]);
        }
      }
    }
    var mode = t.theme === "dark" ? "dark" : "light";
    if (root) {
      root.setAttribute("data-kivai-theme", mode);
      root.classList.toggle("dark", mode === "dark");
      root.style.colorScheme = mode;
      var app = t.appearance || {};
      if (app.active) root.setAttribute("data-kivai-appearance", "on");
      else root.removeAttribute("data-kivai-appearance");
      if (app.active && app.hasBackground) root.setAttribute("data-kivai-appearance-image", "on");
      else root.removeAttribute("data-kivai-appearance-image");
    }
    try { document.dispatchEvent(new CustomEvent("kivai-theme-change", {detail: t})); } catch (e) {}
    for (var i = 0; i < themeSubs.length; i++) {
      try { themeSubs[i](t); } catch (err) {}
    }
  }
  window.addEventListener("message", function(e) {
    if (e.source !== window.parent) return;
    var d = e.data;
    if (d && d.__kivaiTheme === 1) { applyTheme(d); return; }
    if (!d || d.__kivaiBridge !== 1 || typeof d.id !== "number") return;
    var p = pending.get(d.id);
    if (!p) return;
    pending.delete(d.id);
    if (d.ok) p.resolve(d.result);
    else p.reject(new Error(String(d.error || "扩展动作失败")));
  });
  // 快捷键桥：工具页面的 keydown 到不了宿主（独立窗口/沙箱 iframe 各是一份
  // 文档）。只上报「可能是快捷键」的组合（带 Ctrl/Alt，或 F1-F24），按
  // `Ctrl+Shift+E` 的形状交给宿主；不命中宿主快捷键表的会在那边丢掉，
  // 页面自己怎么处理这些按键不受影响。
  window.addEventListener("keydown", function(e) {
    if (e.defaultPrevented || e.isComposing || !e.key || e.key === "+") return;
    var k = e.key;
    if (k === "Control" || k === "Alt" || k === "Shift" || k === "Meta" || k === "OS" || k === "AltGraph") return;
    var fnKey = /^F([1-9]|1\d|2[0-4])$/i.test(k);
    if (!e.ctrlKey && !e.altKey && !fnKey) return;
    var key;
    if (k === " ") key = "Space";
    else if (k === "Escape" || k === "Esc") key = "Esc";
    else if (k.indexOf("Arrow") === 0) key = k.slice(5);
    else if (k.length === 1) key = k.toUpperCase();
    else if (fnKey) key = k.toUpperCase();
    else key = k;
    var parts = [];
    if (e.ctrlKey) parts.push("Ctrl");
    if (e.altKey) parts.push("Alt");
    if (e.shiftKey) parts.push("Shift");
    parts.push(key);
    window.parent.postMessage({__kivaiKeys: 1, binding: parts.join("+")}, "*");
  }, true);
  var api = Object.freeze({
    theme: Object.freeze({
      get: function() { return themeState; },
      subscribe: function(fn) {
        if (typeof fn !== "function") return function() {};
        themeSubs.push(fn);
        if (themeState) { try { fn(themeState); } catch (e) {} }
        return function() {
          var i = themeSubs.indexOf(fn);
          if (i >= 0) themeSubs.splice(i, 1);
        };
      }
    }),
    action: function(id, input) {
      return call("action", {id: String(id), input: input === undefined ? {} : input});
    },
    native: function(tool, args) {
      return call("native", {tool: String(tool), args: args === undefined ? {} : args});
    },
    run: function(program, args, options) {
      return call("run", {
        program: String(program),
        args: Array.isArray(args) ? args.map(function(a) { return String(a); }) : [],
        options: options === undefined ? {} : options
      });
    },
    window: Object.freeze({
      setTitle: function(t) { return call("setTitle", {title: String(t)}); },
      close: function() { return call("close", {}); }
    }),
    storage: Object.freeze({
      get: function(k) { return call("storageGet", {key: String(k)}); },
      set: function(k, v) {
        return call("storageSet", {
          key: String(k),
          value: typeof v === "string" ? v : JSON.stringify(v)
        });
      }
    })/*MCP_BRIDGE*//*APPEARANCE_BRIDGE*/
  });
  Object.defineProperty(window, "kivai", {
    value: api, configurable: false, writable: false
  });
})();"#;
    template
        .replace("/*MCP_BRIDGE*/", if include_mcp { MCP_BRIDGE } else { "" })
        .replace("/*APPEARANCE_BRIDGE*/", APPEARANCE_BRIDGE)
}

// ─────────────────────────── 生命周期 ───────────────────────────

fn notify_hosts(app: &AppHandle) {
    let _ = app.emit_to(MAIN_LABEL, HOSTS_CHANGED, ());
}

/// 一个独立工具窗口消失时收回登记。主窗口的 `CloseRequested` 会藏起来，扩展
/// 窗口的关闭走这里——见 `lib.rs` 的窗口事件。
pub fn forget_window(app: &AppHandle, state: &AppState, label: &str) {
    let Some(host) = state.extension_hosts.get_native(label) else {
        return;
    };
    state.extension_ui_pending.clear_host(host.key());
    state.extension_hosts.remove_native(label);
    state.extension_windows.close(&host.extension_id);
    notify_hosts(app);
}

/// 深度AI 关闭/工作目录变了时，把所有工具宿主和待确认项一起收掉。
///
/// 用户 2026-10-25 定的：深度AI 关着时，扩展标题栏、管理器扩展区和已打开的
/// 工具窗口一起关闭/隐藏。窗口和门禁是同一件事的两面，不能留一个还开着的旧窗口。
pub fn close_all(app: &AppHandle, state: &AppState) {
    state.extension_ui_pending.clear();
    for host in state.extension_hosts.drain() {
        state.extension_windows.close(&host.extension_id);
        // 内嵌宿主的 label 仍是 ext-<id>，没有同名原生窗口；这里必须按形态分支，
        // 绝不能拿 label 去关任意窗口。
        if host.host == UiHost::Window
            && let Some(window) = app.get_webview_window(&host.label)
        {
            let _ = window.close();
        }
        // 内嵌形态没有窗口可关；它名下的 shell 和浏览器标签页得在这里一起收掉。
        if let Some(process_id) = host.process_id.as_deref() {
            crate::terminal::close_process_terminals(state, process_id);
            crate::browser::close_process_browser(state, process_id);
        }
    }
    notify_hosts(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_encoding_keeps_slashes_and_escapes_spaces() {
        assert_eq!(encode_path("a b/c.png"), "a%20b/c.png");
        assert_eq!(percent_decode("a%20b/c.png"), "a b/c.png");
    }

    #[test]
    fn safe_relative_rejects_traversal() {
        assert!(safe_relative("../x").is_none());
        assert!(safe_relative("ui/../../x").is_none());
        assert!(safe_relative("a/b.png").is_some());
        assert!(safe_relative("C:/x").is_none());
        assert!(safe_relative("a\\b").is_none());
    }

    #[test]
    fn icon_is_read_as_a_data_url_and_falls_back_to_none() {
        let dir = std::env::temp_dir().join(format!(
            "kivai-ext-icon-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(dir.join("icon.png"), [137, 80, 78, 71]).expect("write icon");

        let mut package = ExtensionPackage {
            manifest: super::super::manifest::ExtensionManifest {
                schema: 1,
                kind: ExtensionKind::Tool,
                id: "demo".into(),
                name: "demo".into(),
                version: "1.0.0".into(),
                description: "demo".into(),
                icon: Some("icon.png".into()),
                default_enabled: false,
                capabilities: Vec::new(),
                policy_scopes: Vec::new(),
                ui: None,
                actions: Vec::new(),
                mcp: None,
                voice: None,
                ocr: None,
                tts: None,
            },
            manifest_hash: String::new(),
            root: dir.clone(),
            scope: crate::tools::ToolScope::Global,
            built_in: false,
        };
        assert_eq!(
            icon_data_url(&package).as_deref(),
            Some("data:image/png;base64,iVBORw==")
        );

        package.manifest.icon = Some(String::new());
        assert!(icon_data_url(&package).is_none(), "空 icon 用默认图标");

        package.manifest.icon = Some("missing.png".into());
        assert!(icon_data_url(&package).is_none(), "文件缺失用默认图标");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inside_is_segment_aware() {
        let root = Path::new("C:\\work\\ui");
        assert!(inside(Path::new("C:\\work\\ui\\a.png"), root));
        assert!(!inside(Path::new("C:\\work\\ui2\\a.png"), root));
    }

    /// 扩展 iframe 没有 `allow-same-origin`，module 请求带 `Origin: null`；
    /// 少了这个头，`<script type="module">` 会被浏览器拦掉。
    #[test]
    fn ui_files_are_readable_by_module_scripts() {
        let res = ui_file_response(b"export {};".to_vec(), "text/javascript").expect("response");
        assert_eq!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript")
        );
    }

    fn test_package(id: &str, host: UiHost) -> Arc<ExtensionPackage> {
        Arc::new(ExtensionPackage {
            manifest: super::super::manifest::ExtensionManifest {
                schema: 1,
                kind: ExtensionKind::Tool,
                id: id.into(),
                name: format!("{id} 工具"),
                version: "1.0.0".into(),
                description: "demo".into(),
                icon: Some(String::new()),
                default_enabled: false,
                capabilities: Vec::new(),
                policy_scopes: Vec::new(),
                mcp: None,
                voice: None,
                ocr: None,
                tts: None,
                ui: Some(UiSpec {
                    mode: super::super::manifest::UiMode::Html,
                    host,
                    entry: "ui/index.html".into(),
                    title: "Demo".into(),
                    width: UiSpec::DEFAULT_WIDTH,
                    height: UiSpec::DEFAULT_HEIGHT,
                    min_width: UiSpec::DEFAULT_MIN_WIDTH,
                    min_height: UiSpec::DEFAULT_MIN_HEIGHT,
                }),
                actions: Vec::new(),
            },
            manifest_hash: String::new(),
            root: std::env::temp_dir(),
            scope: crate::tools::ToolScope::Global,
            built_in: false,
        })
    }

    fn test_host(
        id: &str,
        host: UiHost,
        process_id: Option<&str>,
        opened_ms: i64,
    ) -> Arc<HostWindow> {
        let label = label_for(id);
        Arc::new(HostWindow {
            label: label.clone(),
            session_id: "session".into(),
            extension_id: id.into(),
            package: test_package(id, host),
            entry: "index.html".into(),
            host,
            process_id: process_id.map(str::to_string),
            owner_label: if host == UiHost::Window {
                label
            } else {
                MAIN_LABEL.into()
            },
            title: Mutex::new("Demo".into()),
            opened_ms,
        })
    }

    #[test]
    fn entry_url_puts_the_process_token_first_only_for_embedded() {
        let window = test_host("demo", UiHost::Window, None, 1);
        assert_eq!(
            window.entry_url(),
            format!("{EXT_ORIGIN}/demo/index.html")
        );
        let embedded = test_host("demo", UiHost::Embedded, Some("proc-abc"), 1);
        assert_eq!(
            embedded.entry_url(),
            format!("{EXT_ORIGIN}/proc-abc/demo/index.html")
        );
        assert_eq!(embedded.key(), "proc-abc");
        assert_eq!(window.key(), "ext-demo");
    }

    #[test]
    fn registry_keeps_native_and_embedded_apart() {
        let reg = HostRegistry::new();
        let generation = reg.generation();
        let native = test_host("alpha", UiHost::Window, None, 1);
        let embedded = test_host("beta", UiHost::Embedded, Some("proc-1"), 2);
        let inserted = reg
            .insert_if_current(native.clone(), generation)
            .expect("insert native");
        assert!(Arc::ptr_eq(&inserted, &native));
        let inserted = reg
            .insert_if_current(embedded.clone(), generation)
            .expect("insert embedded");
        assert!(Arc::ptr_eq(&inserted, &embedded));

        assert!(reg.get_native("ext-alpha").is_some());
        assert!(reg.get_embedded("proc-1").is_some());
        assert!(reg.get_native("ext-beta").is_none());
        assert!(reg.get_embedded("ext-alpha").is_none());
        assert!(reg.get_native(MAIN_LABEL).is_none());

        // 同一扩展并发打开只留一个进程；第二个请求拿到已有的那个。
        let first = test_host("same", UiHost::Embedded, Some("proc-a"), 1);
        let second = test_host("same", UiHost::Embedded, Some("proc-b"), 2);
        let a = reg
            .insert_if_current(first.clone(), generation)
            .expect("first");
        let b = reg.insert_if_current(second, generation).expect("second");
        assert!(Arc::ptr_eq(&a, &b));
        assert!(reg.get_embedded("proc-b").is_none());
    }

    #[test]
    fn registry_rejects_mixing_host_modes_for_one_extension() {
        let reg = HostRegistry::new();
        let generation = reg.generation();
        reg.insert_if_current(test_host("mix", UiHost::Window, None, 1), generation)
            .expect("insert window");
        let err = reg
            .insert_if_current(
                test_host("mix", UiHost::Embedded, Some("proc-mix"), 2),
                generation,
            )
            .expect_err("两种形态不能并存");
        assert!(
            format!("{err}").contains("EXT_HOST_MODE_MISMATCH"),
            "{err}"
        );
    }

    #[test]
    fn registry_drain_invalidates_in_flight_opens() {
        let reg = HostRegistry::new();
        let generation = reg.generation();
        let opened = reg.drain();
        assert!(opened.is_empty());
        assert!(reg.generation() != generation);
        let err = reg
            .insert_if_current(
                test_host("late", UiHost::Embedded, Some("proc-late"), 1),
                generation,
            )
            .expect_err("旧 generation 不能再插入");
        assert!(format!("{err}").contains("扩展上下文已切换"), "{err}");
    }

    #[test]
    fn embedded_processes_are_listed_owner_scoped_and_newest_first() {
        let reg = HostRegistry::new();
        let generation = reg.generation();
        for host in [
            test_host("older", UiHost::Embedded, Some("proc-old"), 10),
            test_host("newer", UiHost::Embedded, Some("proc-new"), 30),
            test_host("native", UiHost::Window, None, 20),
        ] {
            reg.insert_if_current(host, generation).expect("insert");
        }
        let listed: Vec<_> = reg
            .list_embedded(MAIN_LABEL)
            .iter()
            .map(|host| host.extension_id.clone())
            .collect();
        assert_eq!(listed, ["newer", "older"]);
        assert!(reg.list_embedded("ext-native").is_empty());
    }

    #[test]
    fn resolve_host_requires_the_matching_kind_and_caller() {
        let reg = HostRegistry::new();
        let generation = reg.generation();
        reg.insert_if_current(test_host("alpha", UiHost::Window, None, 1), generation)
            .expect("native");
        reg.insert_if_current(
            test_host("beta", UiHost::Embedded, Some("proc-1"), 2),
            generation,
        )
        .expect("embedded");

        assert!(resolve_host(&reg, "ext-alpha", None).is_ok());
        assert!(resolve_host(&reg, MAIN_LABEL, None).is_err(), "主窗口没有 native 宿主");
        assert!(resolve_host(&reg, MAIN_LABEL, Some("proc-1")).is_ok());
        assert!(
            resolve_host(&reg, "ext-beta", Some("proc-1")).is_err(),
            "独立窗口不能冒充内嵌进程"
        );
        assert!(resolve_host(&reg, MAIN_LABEL, Some("proc-nope")).is_err());
        assert!(resolve_host(&reg, "ext-alpha", Some("proc-1")).is_err());
    }

    #[test]
    fn parse_ui_path_separates_native_and_embedded_routes() {
        assert_eq!(
            parse_ui_path("ext-demo", "/demo/app.js").expect("native"),
            UiPath::Native {
                extension_id: "demo",
                rest: "app.js",
            }
        );
        assert_eq!(
            parse_ui_path(MAIN_LABEL, "/proc-1/demo/app.js").expect("embedded"),
            UiPath::Embedded {
                process_id: "proc-1",
                extension_id: "demo",
                rest: "app.js",
            }
        );
        assert_eq!(
            parse_ui_path(MAIN_LABEL, "/proc-1/demo").expect("entry"),
            UiPath::Embedded {
                process_id: "proc-1",
                extension_id: "demo",
                rest: "",
            }
        );
        assert!(parse_ui_path("ext-demo", "/proc-1/demo/app.js").is_err());
        assert!(parse_ui_path(MAIN_LABEL, "/demo/app.js").is_err());
        assert!(parse_ui_path(MAIN_LABEL, "/proc-1").is_err());
        assert!(parse_ui_path("ext-demo", "demo/app.js").is_err());
    }

    fn pending_for(host_key: &str) -> PendingUiAction {
        PendingUiAction {
            host_key: host_key.into(),
            session_id: "session".into(),
            extension_id: "demo".into(),
            package: test_package("demo", UiHost::Embedded),
            kind: PendingKind::Extension {
                action: ActionSpec {
                    id: "read".into(),
                    title: "读".into(),
                    description: String::new(),
                    parameters: Value::Object(Default::default()),
                    expose: Expose::Both,
                    requires_window: false,
                    needs_confirmation: true,
                    limits: Default::default(),
                    exec: super::super::manifest::Exec::FileRead {
                        path: "a.txt".into(),
                        encoding: super::super::manifest::ReadEncoding::Utf8,
                        max_bytes: 1024,
                    },
                },
                input: Value::Null,
            },
            created_ms: now_ms(),
        }
    }

    #[test]
    fn pending_token_is_only_consumed_by_its_own_host() {
        let pending = PendingRegistry::new();
        let token = pending.insert(pending_for("proc-1")).expect("token");
        assert!(pending.take_for(&token, "proc-2").is_none(), "错误宿主不能吃掉 token");
        assert!(pending.take_for(&token, "proc-1").is_some());
        assert!(pending.take_for(&token, "proc-1").is_none(), "单次有效");

        let token = pending.insert(pending_for("proc-3")).expect("token");
        pending.clear_host("proc-3");
        assert!(pending.take_for(&token, "proc-3").is_none());
    }

    #[test]
    fn pending_keeps_the_kind_it_was_created_with() {
        let pending = PendingRegistry::new();
        let token = pending
            .insert(PendingUiAction {
                host_key: "proc-1".into(),
                session_id: "session".into(),
                extension_id: "demo".into(),
                package: test_package("demo", UiHost::Embedded),
                kind: PendingKind::Run {
                    program: "cmd.exe".into(),
                    args: vec!["/c".into(), "dir".into()],
                    cwd: None,
                    mode: RunMode::Capture,
                },
                created_ms: now_ms(),
            })
            .expect("token");
        match pending.take_for(&token, "proc-1").expect("pending").kind {
            PendingKind::Run {
                program,
                args,
                cwd,
                mode,
            } => {
                assert_eq!(program, "cmd.exe");
                assert_eq!(args, vec!["/c".to_string(), "dir".to_string()]);
                assert!(cwd.is_none());
                assert_eq!(mode, RunMode::Capture);
            }
            other => panic!("类型被换了：{other:?}"),
        }
    }

    #[test]
    fn run_options_only_accept_cwd_and_mode() {
        assert_eq!(parse_run_options(None).expect("默认"), (None, RunMode::Capture));
        let (cwd, mode) = parse_run_options(Some(serde_json::json!({
            "cwd": "C:\\tmp",
            "mode": "detach"
        })))
        .expect("合法选项");
        assert_eq!(cwd.as_deref(), Some("C:\\tmp"));
        assert_eq!(mode, RunMode::Detach);
        assert!(
            parse_run_options(Some(serde_json::json!({ "shell": true }))).is_err(),
            "多出来的键必须拒绝"
        );
        assert!(parse_run_options(Some(serde_json::json!({ "mode": "background" }))).is_err());
        assert!(parse_run_options(Some(serde_json::json!({ "cwd": 3 }))).is_err());
        assert!(parse_run_options(Some(serde_json::json!([1]))).is_err());
    }

    #[test]
    fn bridge_is_offered_only_in_subframes() {
        let script = bridge_script(false);
        assert!(script.contains("window.parent === window"));
        assert!(script.contains("__kivaiBridge"));
    }

    /// 主题快照对**所有**扩展页面开放：它只接收宿主推来的颜色/透明度，
    /// 不带任何可以反过来调用宿主的能力，所以不按清单能力裁剪。
    #[test]
    fn theme_snapshot_is_available_without_any_capability() {
        let plain = bridge_script(false);
        assert!(plain.contains("__kivaiTheme === 1"));
        assert!(plain.contains("kivai-theme-change"));
        assert!(plain.contains("theme: Object.freeze"));
        assert!(plain.contains("themeSubs"));
    }

    /// UI 桥只多了两个方法，参数逐字段构造：`run` 的 args 一定转成字符串数组，
    /// `native` 的 args 原样交给后端（后端再按对象校验）。
    #[test]
    fn bridge_exposes_native_and_run() {
        let script = bridge_script(false);
        assert!(script.contains(r#"call("native", {tool: String(tool), args: args === undefined ? {} : args})"#));
        assert!(script.contains("Array.isArray(args) ? args.map(function(a) { return String(a); }) : []"));
        assert!(script.contains(r#"call("run", {"#));
    }

    /// MCP 管理方法只出现在声明了 `mcp.manage` 的工具窗口 bridge 里；普通扩展
    /// 窗口连 `mcpConfigRead` 这个名字都看不到。内置包和用户包走同一个开关。
    #[test]
    fn mcp_bridge_methods_require_the_mcp_manage_capability() {
        let plain = bridge_script(false);
        assert!(!plain.contains("mcpConfigRead"));
        assert!(!plain.contains("mcpServerSave"));

        let mcp = bridge_script(true);
        for method in [
            "mcpConfigRead",
            "mcpServerSave",
            "mcpServerDelete",
            "mcpServerSetEnabled",
            "mcpServerTest",
            "mcpAllowRemove",
            "mcpConfigOpen",
            "mcpLocalEnvSave",
            "mcpPluginTest",
            "relayInfo",
            "relayDirOpen",
        ] {
            assert!(mcp.contains(method), "缺 {method}");
        }
        assert!(mcp.contains("window.parent === window"), "基础约束还在");
    }

    /// 外观桥对**所有**工具页面开放，不要求清单声明 `appearance.apply`，
    /// 也不进授权框（2026-11-06 用户定）。
    #[test]
    fn appearance_bridge_is_offered_to_every_tool_page() {
        let script = bridge_script(false);
        for method in [
            "appearanceGet",
            "appearanceUpload",
            "appearanceRemoveBackground",
            "appearanceApply",
            "appearancePreview",
            "appearanceReset",
        ] {
            assert!(script.contains(method), "缺 {method}");
        }
        assert!(script.contains("window.parent === window"), "基础约束还在");
    }
}
