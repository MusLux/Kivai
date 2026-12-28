//! 浏览器 —— 宿主自己画、默认**只让用户亲手操作**的网页视图。
//!
//! ## 和终端同一条规矩
//!
//! 这一层默认没有任何一点落在模型那一侧：
//!
//! - 它不在 `deep::registry::TOOLS` 里。模型能用的只有 [`crate::deep::tools::page`]
//!   那个**只读**工具，而且只在用户这一轮明确让他看时才拿得到（见那里的说明）；
//! - **完全权限**下多一个口子：[`crate::deep::tools::browser`]（`kivai_browser`）
//!   可以打开地址、前进/后退/刷新、列出/新建/切换/关闭标签。它由
//!   [`BrowserControl`] 实现，**不**创建浏览器界面，只驱动用户已经打开的那个；
//!   点击页面元素、输入文字、执行页面脚本仍然没有工具；
//! - 浏览器包的清单零 `actions`、零 `capabilities`（`manifest::parse` 直接拒），
//!   包代码根本不会运行（`resolve_tool_ui` 对宿主画的形态提前返回）；
//! - 下面这十几个命令只接**主 webview**（`require_main_webview`）并且只认内置的
//!   浏览器进程（`require_browser_host`），和终端完全同构；
//! - 远程页面即使拿到 `__TAURI_INTERNALS__` 也过不了主 webview 的 label 检查。
//!
//! 结论：**点击、输入始终只能由人做；导航和切标签默认只有人能做，完全权限下
//! 模型可以经 `kivai_browser` 做**。
//!
//! ## 为什么是子 webview
//!
//! 工具页面用 iframe，而普通网站会用 `X-Frame-Options` / CSP 挡住它。
//! 唯一能把任意网页放进 Kivai 窗口里的办法是 Tauri 的 child webview（`Window::add_child`），
//! 它靠系统自带的 WebView2 渲染，所以登录状态和 Cookie 跟着 WebView2 的用户数据
//! 目录自动落盘。只有点最右边那个 ↗ 时才交给「系统默认浏览器」。
//!
//! ## 锁纪律（**不许违反**）
//!
//! 所有锁只覆盖状态读写，**绝不持锁调用** `webview.navigate/show/hide/set_bounds/
//! close/url`。理由不是洁癖：`add_child` 的实现是「投递到主线程 + 阻塞等结果」，
//! 而主线程上的 `on_page_load` 回调也要拿这把注册表锁。命令线程如果一边持锁一边
//! 等主线程，就会和回调互等，死锁。所以一律「锁里取出句柄 → 放锁 → 再调用」。
//!
//! ## 历史模型
//!
//! Tauri 没有暴露 WebView2 的 goBack/goForward，所以每个标签自己维护两套栈。
//! 跨文档导航在 `on_page_load(Finished)` 里按最终地址提交一次（重定向链不会把
//! 每一跳都塞进历史）；站点内 `history.pushState` 不触发事件，由前端每 1.2 秒
//! 轮询 `browser_tab_list` 时带回，按「非命令发起的新地址」入 `back`。

use crate::deep::extension::host::{self, MAIN_LABEL};
use crate::deep::tools::opener;
use crate::error::{fail, KivaiError, Result};
use crate::state::AppState;
use crate::tools::{BrowserAction, BrowserControl, PageSnapshot, PageSource, ToolFailure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tauri::webview::{NewWindowResponse, PageLoadEvent, PageLoadPayload};
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Position, Rect, Size, State, Url,
    Webview, WebviewBuilder, WebviewUrl,
};

/// 标签页状态变化。只发给主 webview——广播的话浏览器页面自己也会收到一份。
pub const STATE_EVENT: &str = "browser:state";

/// 一个浏览器进程最多同时开几个标签页。
///
/// 和终端同一个理由：不是安全边界（每个标签都只由用户自己开），是防手滑。
const MAX_TABS: usize = 12;

/// 读页面（`kivai_read_page`）的超时。脚本很小，正常几十毫秒就回来了。
const READ_TIMEOUT: Duration = Duration::from_secs(3);

/// 交给模型的正文上限（字符）。页面全文有几万字，整页塞进上下文既贵又把
/// 真正有用的部分淹掉。
pub const PAGE_TEXT_LIMIT: usize = 8000;

/// 读页面的固定脚本。**不做任何字符串插值**——它是常量，页面内容碰不到它。
///
/// JS 侧先截 40000 个 UTF-16 单元：超长页面整段序列化回来要几 MB，而 Rust 侧
/// 反正只留 8000 字符。包一层 try 是为了 `document.body` 还没就绪时不报错。
const READ_SCRIPT: &str = "(() => { try { const body = document.body; \
     return { url: String(location.href), title: String(document.title || ''), \
     text: ((body && body.innerText) || '').slice(0, 40000) }; } \
     catch (e) { return { url: '', title: '', text: '' }; } })()";

/// 一个标签页在界面上需要知道的全部东西。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabInfo {
    pub tab_id: String,
    pub url: Option<String>,
    pub title: String,
    pub can_back: bool,
    pub can_forward: bool,
    pub loading: bool,
    pub loaded: bool,
}

/// 一个进程的全部标签页。主 webview 重载后靠它恢复。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabsInfo {
    pub process_id: String,
    pub tabs: Vec<BrowserTabInfo>,
    pub active_tab_id: Option<String>,
}

/// `browser:state` 的载荷：扁平的一页状态 + 它属于哪个进程。
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BrowserStatePayload {
    process_id: String,
    #[serde(flatten)]
    tab: BrowserTabInfo,
}

/// 原生子视图的位置和尺寸。单位是 **Tauri 的 logical px**
/// （= 前端 CSS px × `fontZoom(fontScale)`，由 `BrowserView` 算好传进来）。
#[derive(Clone, Copy, Debug)]
struct Bounds {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Bounds {
    fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self> {
        // 前端算错（NaN、0 宽）时不能原样交给 WebView2——那会把子视图缩成一条线，
        // 看起来像「浏览器打不开」，而且再也不会有事件告诉你。
        if ![x, y, width, height].iter().all(|v| v.is_finite()) {
            return fail("浏览器区域的位置不合法。");
        }
        if width < 1.0 || height < 1.0 {
            return fail("浏览器区域太小了。");
        }
        Ok(Self {
            x,
            y,
            width: width.min(100_000.0),
            height: height.min(100_000.0),
        })
    }

    fn rect(self) -> Rect {
        Rect {
            position: Position::Logical(LogicalPosition::new(self.x, self.y)),
            size: Size::Logical(LogicalSize::new(self.width, self.height)),
        }
    }
}

struct BrowserTab {
    tab_id: String,
    /// 首次导航时懒创建。空白标签没有它。
    webview: Option<Webview>,
    /// 最近一次**已提交**的地址（重定向之后是最终地址）。
    url: Option<Url>,
    title: String,
    back: Vec<Url>,
    forward: Vec<Url>,
    loaded: bool,
    loading: bool,
    /// 懒创建进行中。并发导航看到它就直接返回「正在打开」，
    /// 不会撞同一个 webview label。
    creating: bool,
    /// 这一次加载是后退/前进/导航命令发起的（不是站点自己跳的）。
    self_nav: bool,
}

impl BrowserTab {
    fn new(tab_id: String) -> Self {
        Self {
            tab_id,
            webview: None,
            url: None,
            title: String::new(),
            back: Vec::new(),
            forward: Vec::new(),
            loaded: false,
            loading: false,
            creating: false,
            self_nav: false,
        }
    }

    fn info(&self) -> BrowserTabInfo {
        BrowserTabInfo {
            tab_id: self.tab_id.clone(),
            url: self.url.as_ref().map(|u| u.to_string()),
            title: self.title.clone(),
            can_back: !self.back.is_empty(),
            can_forward: !self.forward.is_empty(),
            loading: self.loading,
            loaded: self.loaded,
        }
    }
}

#[derive(Default)]
struct BrowserProcess {
    tabs: Vec<BrowserTab>,
    active: Option<String>,
    /// 面板是否处于前台。由前端通知：切到对话/终端、被对话框盖住时是 false。
    visible: bool,
    /// 所有标签共用同一块区域。
    bounds: Option<Bounds>,
    /// 最近一次被用户操作的时间序。模型只读时据此挑「用户最后在用的那个」。
    focus_seq: u64,
}

/// 注册表的可共享部分。回调（`on_page_load` 等）只需要它，不需要整个注册表。
struct Inner {
    processes: Mutex<HashMap<String, BrowserProcess>>,
}

/// 应用里所有浏览器进程。挂在 `AppState` 上，跨命令存在。
pub struct BrowserRegistry {
    inner: Arc<Inner>,
    next_focus: AtomicU64,
    /// `AppHandle` 在 `AppState::new` 的时候还拿不到，由 `lib.rs` 的 setup 补进来。
    ///
    /// 显式命令的调用方本来就有 `AppHandle`，但模型的工具执行路径（`ToolCtx`）
    /// 里没有；`kivai_browser` 要发 `browser:state`、第一次导航要建子 webview，
    /// 两件事都需要它。存一份比把 `AppHandle` 一路塞进 `AgentEnv`/`ToolCtx` 干净。
    app: OnceLock<AppHandle>,
}

impl Default for BrowserRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                processes: Mutex::new(HashMap::new()),
            }),
            next_focus: AtomicU64::new(1),
            app: OnceLock::new(),
        }
    }
}

impl BrowserRegistry {
    fn table(&self) -> Result<MutexGuard<'_, HashMap<String, BrowserProcess>>> {
        self.inner
            .processes
            .lock()
            .map_err(|_| KivaiError::Msg("浏览器状态被破坏了，请重启 Kivai。".into()))
    }

    fn touch(&self, process: &mut BrowserProcess) {
        process.focus_seq = self.next_focus.fetch_add(1, Ordering::Relaxed);
    }

    /// 由 `lib.rs` 的 setup 调用一次。重复调用无害（只保留第一次）。
    pub fn attach(&self, app: AppHandle) {
        let _ = self.app.set(app);
    }

    fn app_handle(&self) -> std::result::Result<&AppHandle, ToolFailure> {
        self.app.get().ok_or_else(|| {
            ToolFailure::failed("浏览器还没准备好（应用还没初始化完），请重启 Kivai。")
        })
    }

    /// 模型操作时挑「用户最后在用的那个浏览器」，和 [`PageSource::current_page`]
    /// 同一条选择规则。返回进程 id 和它的活动标签（可能还没有标签）。
    fn focused_process(&self) -> std::result::Result<(String, Option<String>), ToolFailure> {
        let table = self
            .inner
            .processes
            .lock()
            .map_err(|_| ToolFailure::failed("浏览器状态被破坏了，请重启 Kivai。"))?;
        let mut best: Option<(&String, &BrowserProcess)> = None;
        for (id, process) in table.iter() {
            if best
                .map(|(_, b)| process.focus_seq >= b.focus_seq)
                .unwrap_or(true)
            {
                best = Some((id, process));
            }
        }
        let Some((id, process)) = best else {
            return Err(ToolFailure::failed(
                "现在没有打开的浏览器工具。请用户先在工具面板里打开浏览器。",
            ));
        };
        Ok((id.clone(), process.active.clone()))
    }

    /// 新建一个空白标签（**不建 webview**，第一次导航时才建）。
    pub fn open_tab(&self, process_id: &str) -> Result<BrowserTabInfo> {
        let info = {
            let mut table = self.table()?;
            let process = table
                .entry(process_id.to_string())
                .or_insert_with(BrowserProcess::default);
            if process.tabs.len() >= MAX_TABS {
                return fail(format!(
                    "一个浏览器窗口最多同时开 {MAX_TABS} 个标签页，先关掉一个。"
                ));
            }
            let tab = BrowserTab::new(format!("bt-{}", crate::db::new_id()));
            let info = tab.info();
            process.tabs.push(tab);
            process.active = Some(info.tab_id.clone());
            self.touch(process);
            info
        };
        self.sync_visibility(process_id);
        Ok(info)
    }

    /// 列标签，同时把每个已加载标签的**实时地址**读回来。
    ///
    /// 站点用 `history.pushState` 换地址时 `on_page_load` 不响，前端每 1.2 秒
    /// 轮询这一条，地址栏才能跟上。只在 `!loading` 时读，免得把重定向的中间态
    /// 写进历史。
    pub fn list_tabs(&self, process_id: &str, app: &AppHandle) -> Result<BrowserTabsInfo> {
        let reads: Vec<(String, Webview)> = {
            let table = self.table()?;
            let Some(process) = table.get(process_id) else {
                return Ok(BrowserTabsInfo {
                    process_id: process_id.to_string(),
                    tabs: Vec::new(),
                    active_tab_id: None,
                });
            };
            process
                .tabs
                .iter()
                .filter(|tab| tab.loaded && !tab.loading)
                .filter_map(|tab| tab.webview.clone().map(|w| (tab.tab_id.clone(), w)))
                .collect()
        };

        // 读地址会投递到主线程，**必须在锁外做**。
        let mut fresh = Vec::new();
        for (tab_id, webview) in reads {
            if let Ok(url) = webview.url()
                && matches!(url.scheme(), "http" | "https")
            {
                fresh.push((tab_id, url));
            }
        }

        let (info, changed) = {
            let mut table = self.table()?;
            let Some(process) = table.get_mut(process_id) else {
                return Ok(BrowserTabsInfo {
                    process_id: process_id.to_string(),
                    tabs: Vec::new(),
                    active_tab_id: None,
                });
            };
            let mut changed = Vec::new();
            for (tab_id, url) in fresh {
                if let Some(tab) = process.tabs.iter_mut().find(|t| t.tab_id == tab_id)
                    && tab.loaded
                    && !tab.loading
                    && tab.url.as_ref() != Some(&url)
                {
                    // 站点自己换了地址（pushState）。按「非命令发起的新地址」入 back：
                    // 后退会整页回到上一个地址，不恢复 SPA 内部状态。
                    if let Some(prev) = tab.url.replace(url) {
                        tab.back.push(prev);
                        tab.forward.clear();
                    }
                    changed.push(tab.info());
                }
            }
            let info = BrowserTabsInfo {
                process_id: process_id.to_string(),
                tabs: process.tabs.iter().map(BrowserTab::info).collect(),
                active_tab_id: process.active.clone(),
            };
            (info, changed)
        };
        for tab in changed {
            emit_state(app, process_id, &tab);
        }
        Ok(info)
    }

    pub fn close_tab(&self, process_id: &str, tab_id: &str) -> Result<BrowserTabsInfo> {
        let (webview, info) = {
            let mut table = self.table()?;
            let Some(process) = table.get_mut(process_id) else {
                return Ok(BrowserTabsInfo {
                    process_id: process_id.to_string(),
                    tabs: Vec::new(),
                    active_tab_id: None,
                });
            };
            let Some(index) = process.tabs.iter().position(|t| t.tab_id == tab_id) else {
                return fail("这个标签页已经不在了。");
            };
            let tab = process.tabs.remove(index);
            if process.active.as_deref() == Some(tab_id) {
                process.active = process
                    .tabs
                    .get(index)
                    .or_else(|| process.tabs.get(index.wrapping_sub(1)))
                    .map(|t| t.tab_id.clone());
            }
            let info = BrowserTabsInfo {
                process_id: process_id.to_string(),
                tabs: process.tabs.iter().map(BrowserTab::info).collect(),
                active_tab_id: process.active.clone(),
            };
            (tab.webview, info)
        };
        if let Some(webview) = webview {
            let _ = webview.close();
        }
        self.sync_visibility(process_id);
        Ok(info)
    }

    pub fn set_active(&self, process_id: &str, tab_id: Option<&str>) -> Result<()> {
        {
            let mut table = self.table()?;
            let process = table
                .entry(process_id.to_string())
                .or_insert_with(BrowserProcess::default);
            if let Some(tab_id) = tab_id
                && !process.tabs.iter().any(|t| t.tab_id == tab_id)
            {
                return fail("这个标签页已经不在了。");
            }
            process.active = tab_id.map(str::to_string);
            self.touch(process);
        }
        self.sync_visibility(process_id);
        Ok(())
    }

    pub fn set_visible(&self, process_id: &str, visible: bool) -> Result<()> {
        {
            let mut table = self.table()?;
            let process = table
                .entry(process_id.to_string())
                .or_insert_with(BrowserProcess::default);
            process.visible = visible;
            if visible {
                self.touch(process);
            }
        }
        self.sync_visibility(process_id);
        Ok(())
    }

    /// 主 webview 重载后兜底：所有浏览器子视图都藏起来。
    ///
    /// Rust 侧的 webview 不会随主 webview 的 DOM 卸载，不藏的话旧页面会盖在新界面上。
    pub fn hide_all(&self) {
        let webviews = {
            let Ok(mut table) = self.inner.processes.lock() else {
                return;
            };
            let mut out = Vec::new();
            for process in table.values_mut() {
                process.visible = false;
                out.extend(process.tabs.iter().filter_map(|t| t.webview.clone()));
            }
            out
        };
        for webview in webviews {
            let _ = webview.hide();
        }
    }

    pub fn set_bounds(&self, process_id: &str, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        let bounds = Bounds::new(x, y, w, h)?;
        let webviews: Vec<Webview> = {
            let mut table = self.table()?;
            let process = table
                .entry(process_id.to_string())
                .or_insert_with(BrowserProcess::default);
            process.bounds = Some(bounds);
            process.tabs.iter().filter_map(|t| t.webview.clone()).collect()
        };
        for webview in webviews {
            let _ = webview.set_bounds(bounds.rect());
        }
        Ok(())
    }

    /// 导航。空地址或与当前相同 → 刷新；否则（第一次）懒建 webview 再导航。
    ///
    /// **必须在 async 命令里调用**：它内部的 `add_child` 在 Windows 的同步命令/
    /// 事件处理器里会死锁（Tauri 源码里有明确警告）。
    pub async fn navigate(
        &self,
        app: &AppHandle,
        process_id: &str,
        tab_id: &str,
        raw: &str,
    ) -> Result<BrowserTabInfo> {
        enum Plan {
            Reload(Webview),
            Navigate { webview: Webview, url: Url },
            Create { url: Url, bounds: Bounds },
        }

        let (plan, mut info, previous) = {
            let mut table = self.table()?;
            let process = table
                .get_mut(process_id)
                .ok_or_else(|| KivaiError::Msg("这个浏览器进程不存在。".into()))?;
            let tab = process
                .tabs
                .iter_mut()
                .find(|t| t.tab_id == tab_id)
                .ok_or_else(|| KivaiError::Msg("这个标签页已经不在了。".into()))?;
            if tab.creating {
                return fail("页面正在打开，稍等一下再试。");
            }
            let previous = tab.url.clone();
            let target = if raw.trim().is_empty() {
                None
            } else {
                Some(normalize_url(raw)?)
            };
            let plan = match target {
                None => {
                    // 空地址 = 刷新当前页。
                    let Some(webview) = tab.webview.clone() else {
                        return fail("还没有打开任何页面，先输入一个地址。");
                    };
                    tab.loading = true;
                    tab.self_nav = true;
                    Plan::Reload(webview)
                }
                Some(target) if tab.url.as_ref() == Some(&target) && tab.webview.is_some() => {
                    // 地址没变 = 刷新当前页。
                    let webview = tab
                        .webview
                        .clone()
                        .ok_or_else(|| KivaiError::Msg("这个标签页已经关掉了。".into()))?;
                    tab.loading = true;
                    tab.self_nav = true;
                    Plan::Reload(webview)
                }
                Some(target) => {
                    if let Some(old) = tab.url.clone() {
                        tab.back.push(old);
                    }
                    tab.forward.clear();
                    tab.url = Some(target.clone());
                    tab.self_nav = true;
                    tab.loading = true;
                    match tab.webview.clone() {
                        Some(webview) => Plan::Navigate { webview, url: target },
                        None => {
                            let Some(bounds) = process.bounds else {
                                // 没布局好：把刚写进去的状态退回去，别留一个半截标签。
                                tab.url = previous.clone();
                                tab.self_nav = false;
                                tab.loading = false;
                                if let Some(prev) = &previous
                                    && tab.back.last() == Some(prev)
                                {
                                    tab.back.pop();
                                }
                                return fail("浏览器还没布局好，等一下再试。");
                            };
                            tab.creating = true;
                            Plan::Create {
                                url: target,
                                bounds,
                            }
                        }
                    }
                }
            };
            let info = tab.info();
            self.touch(process);
            (plan, info, previous)
        };

        match plan {
            Plan::Reload(webview) => {
                if let Err(e) = webview.reload() {
                    self.mark_navigation_failed(process_id, tab_id);
                    return fail(format!("刷新不出来：{e}"));
                }
            }
            Plan::Navigate { webview, url } => {
                if let Err(e) = webview.navigate(url) {
                    self.mark_navigation_failed(process_id, tab_id);
                    return fail(format!("打不开这个地址：{e}"));
                }
            }
            Plan::Create { url, bounds } => {
                let created = create_webview(
                    app,
                    self.inner.clone(),
                    process_id.to_string(),
                    tab_id.to_string(),
                    url,
                    bounds,
                );
                match created {
                    Ok(webview) => {
                        let kept = {
                            let mut table = self.table()?;
                            let found = table
                                .get_mut(process_id)
                                .and_then(|p| p.tabs.iter_mut().find(|t| t.tab_id == tab_id));
                            match found {
                                Some(tab) if tab.creating => {
                                    tab.webview = Some(webview.clone());
                                    tab.creating = false;
                                    info = tab.info();
                                    true
                                }
                                _ => false,
                            }
                        };
                        // 创建期间标签被关掉了：把这个刚建好的子视图立刻销毁。
                        if !kept {
                            let _ = webview.close();
                            return fail("这个标签页已经关掉了。");
                        }
                    }
                    Err(e) => {
                        // 建不起来：把状态退回导航之前，标签仍是一个空白页。
                        {
                            let mut table = self.table()?;
                            if let Some(tab) = table
                                .get_mut(process_id)
                                .and_then(|p| p.tabs.iter_mut().find(|t| t.tab_id == tab_id))
                            {
                                tab.creating = false;
                                tab.loading = false;
                                tab.self_nav = false;
                                tab.url = previous.clone();
                                if let Some(prev) = &previous
                                    && tab.back.last() == Some(prev)
                                {
                                    tab.back.pop();
                                }
                            }
                        }
                        return Err(e);
                    }
                }
            }
        }

        emit_state(app, process_id, &info);
        self.sync_visibility(process_id);
        Ok(info)
    }

    fn mark_navigation_failed(&self, process_id: &str, tab_id: &str) {
        if let Ok(mut table) = self.inner.processes.lock()
            && let Some(tab) = table
                .get_mut(process_id)
                .and_then(|p| p.tabs.iter_mut().find(|t| t.tab_id == tab_id))
        {
            tab.loading = false;
            tab.self_nav = false;
        }
    }

    fn step_history(
        &self,
        app: &AppHandle,
        process_id: &str,
        tab_id: &str,
        forward: bool,
    ) -> Result<BrowserTabInfo> {
        let (webview, target, previous, info) = {
            let mut table = self.table()?;
            let process = table
                .get_mut(process_id)
                .ok_or_else(|| KivaiError::Msg("这个浏览器进程不存在。".into()))?;
            let tab = process
                .tabs
                .iter_mut()
                .find(|t| t.tab_id == tab_id)
                .ok_or_else(|| KivaiError::Msg("这个标签页已经不在了。".into()))?;
            let Some(webview) = tab.webview.clone() else {
                return fail(if forward {
                    "没有下一页。"
                } else {
                    "没有上一页。"
                });
            };
            let target = if forward {
                tab.forward.pop()
            } else {
                tab.back.pop()
            };
            let Some(target) = target else {
                return fail(if forward {
                    "没有下一页。"
                } else {
                    "没有上一页。"
                });
            };
            let previous = tab.url.clone();
            if let Some(current) = tab.url.take() {
                if forward {
                    tab.back.push(current);
                } else {
                    tab.forward.push(current);
                }
            }
            tab.url = Some(target.clone());
            tab.self_nav = true;
            tab.loading = true;
            let info = tab.info();
            (webview, target, previous, info)
        };

        if let Err(e) = webview.navigate(target.clone()) {
            // 退回：这次后退/前进没有发生，两个栈和地址都要复原。
            if let Ok(mut table) = self.inner.processes.lock()
                && let Some(tab) = table
                    .get_mut(process_id)
                    .and_then(|p| p.tabs.iter_mut().find(|t| t.tab_id == tab_id))
            {
                tab.url = previous;
                tab.self_nav = false;
                tab.loading = false;
                if forward {
                    tab.back.pop();
                    tab.forward.push(target);
                } else {
                    tab.forward.pop();
                    tab.back.push(target);
                }
            }
            return fail(format!("打不开这一页：{e}"));
        }
        emit_state(app, process_id, &info);
        self.sync_visibility(process_id);
        Ok(info)
    }

    pub fn back(&self, app: &AppHandle, process_id: &str, tab_id: &str) -> Result<BrowserTabInfo> {
        self.step_history(app, process_id, tab_id, false)
    }

    pub fn forward(
        &self,
        app: &AppHandle,
        process_id: &str,
        tab_id: &str,
    ) -> Result<BrowserTabInfo> {
        self.step_history(app, process_id, tab_id, true)
    }

    pub fn reload(&self, app: &AppHandle, process_id: &str, tab_id: &str) -> Result<BrowserTabInfo> {
        let (webview, info) = {
            let mut table = self.table()?;
            let tab = table
                .get_mut(process_id)
                .and_then(|p| p.tabs.iter_mut().find(|t| t.tab_id == tab_id))
                .ok_or_else(|| KivaiError::Msg("这个标签页已经不在了。".into()))?;
            let Some(webview) = tab.webview.clone() else {
                return fail("还没有打开任何页面。");
            };
            tab.loading = true;
            tab.self_nav = true;
            (webview, tab.info())
        };
        if let Err(e) = webview.reload() {
            self.mark_navigation_failed(process_id, tab_id);
            return fail(format!("刷新不出来：{e}"));
        }
        emit_state(app, process_id, &info);
        Ok(info)
    }

    /// 用系统默认浏览器打开当前页（地址栏最右边那个 ↗）。
    pub fn open_external(&self, process_id: &str, tab_id: &str) -> Result<()> {
        let url = {
            let table = self.table()?;
            let tab = table
                .get(process_id)
                .and_then(|p| p.tabs.iter().find(|t| t.tab_id == tab_id))
                .ok_or_else(|| KivaiError::Msg("这个标签页已经不在了。".into()))?;
            tab.url.clone()
        };
        let Some(url) = url else {
            return fail("还没有打开任何页面。");
        };
        match url.scheme() {
            "http" | "https" => {
                opener::shell_open_url(url.as_str()).map_err(KivaiError::Msg)
            }
            // 本地只有操作文档一种页面；系统默认浏览器同样能打开它。
            "file" => {
                let Some(expected) = manual_file() else {
                    return fail("当前页面不是一个网页地址。");
                };
                if !same_file(&url, &expected) {
                    return fail("当前页面不是一个网页地址。");
                }
                let path = url
                    .to_file_path()
                    .map_err(|_| KivaiError::Msg("找不到这个文件。".into()))?;
                opener::shell_open(&path).map_err(KivaiError::Msg)
            }
            _ => fail("当前页面不是一个网页地址。"),
        }
    }

    fn sync_visibility(&self, process_id: &str) {
        sync_visibility_inner(&self.inner, process_id);
    }

    /// 把一个进程从注册表里摘掉，然后销毁它名下所有子视图。
    ///
    /// 先在锁里摘、**放锁后**再关：关 webview 会投递到主线程，持锁会死锁。
    pub fn close_process(&self, process_id: &str) {
        let webviews: Vec<Webview> = {
            let Ok(mut table) = self.inner.processes.lock() else {
                return;
            };
            table
                .remove(process_id)
                .map(|process| process.tabs.into_iter().filter_map(|t| t.webview).collect())
                .unwrap_or_default()
        };
        close_webviews(webviews);
    }

    /// 退出前兜底。
    pub fn close_all(&self) {
        let webviews = {
            let Ok(mut table) = self.inner.processes.lock() else {
                return;
            };
            let mut out = Vec::new();
            for (_, process) in table.drain() {
                out.extend(process.tabs.into_iter().filter_map(|t| t.webview));
            }
            out
        };
        close_webviews(webviews);
    }

}

fn close_webviews(webviews: Vec<Webview>) {
    for webview in webviews {
        let _ = webview.close();
    }
}

/// 浏览器工具进程被关掉时，把它名下的标签一起销毁。
///
/// 由 `close_embedded_process` / `close_all` 调。标签页是原生子视图，不随主
/// webview 的 DOM 卸载——不在这里销毁的话，进程没了，网页还盖在界面上。
pub(crate) fn close_process_browser(state: &AppState, process_id: &str) {
    state.browsers.close_process(process_id);
}

/// 按注册表状态把每个子视图显示/藏起来。**先在锁里收齐动作，再在锁外执行。**
///
/// `loading || loaded` 就 show：导航一开始（`navigate` 把 `loading` 置真）就露面，
/// 像系统浏览器那样边下边画。以前等 `loaded`（`Finished` 事件）才 show，整页
/// 没下完前一直空着，隐藏的 WebView2 还会被节流，慢站看着就像打不开。
fn sync_visibility_inner(inner: &Inner, process_id: &str) {
    let actions = {
        let Ok(table) = inner.processes.lock() else {
            return;
        };
        let Some(process) = table.get(process_id) else {
            return;
        };
        process
            .tabs
            .iter()
            .filter_map(|tab| {
                let webview = tab.webview.clone()?;
                let show = process.visible
                    && (tab.loading || tab.loaded)
                    && process.active.as_deref() == Some(tab.tab_id.as_str());
                Some((webview, show))
            })
            .collect::<Vec<_>>()
    };
    for (webview, show) in actions {
        let _ = if show {
            webview.show()
        } else {
            webview.hide()
        };
    }
}

/// 在锁里改一个标签，改完顺手把它的界面状态取出来。
///
/// 回调里只能用这个形状：锁一放就没人知道刚才改的是不是还在的那个标签了。
fn with_tab<T>(
    inner: &Inner,
    process_id: &str,
    tab_id: &str,
    f: impl FnOnce(&mut BrowserTab) -> T,
) -> Option<T> {
    let mut table = inner.processes.lock().ok()?;
    let process = table.get_mut(process_id)?;
    let tab = process.tabs.iter_mut().find(|t| t.tab_id == tab_id)?;
    Some(f(tab))
}

fn emit_state(app: &AppHandle, process_id: &str, tab: &BrowserTabInfo) {
    let _ = app.emit_to(
        MAIN_LABEL,
        STATE_EVENT,
        BrowserStatePayload {
            process_id: process_id.to_string(),
            tab: tab.clone(),
        },
    );
}

fn tab_label(tab_id: &str) -> String {
    format!("browser-{tab_id}")
}

/// 标签之外的地方（地址栏、页面里）能不能开这个地址。
///
/// 只放行 http/https 与 `about:blank`。另外挡掉**会落进 Tauri local 判定**的地址：
/// 主机名以 `.localhost` 结尾的（`tauri.localhost` 这类），以及 dev 下的开发服务器
/// origin。这样页面无法导航到本地 origin 去绕开远程 ACL。
///
/// 普通的 `127.0.0.1` / `localhost` 开发站点照常能开——它们不是 Tauri 的 local
/// origin，对应用来说等同普通网页。
pub(crate) fn navigation_allowed(url: &Url) -> bool {
    match url.scheme() {
        "http" | "https" => {
            let Some(host) = url.host_str() else {
                return false;
            };
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if host.ends_with(".localhost") {
                return false;
            }
            if tauri::is_dev()
                && host == "localhost"
                && url.port_or_known_default() == Some(1420)
            {
                return false;
            }
            true
        }
        // 唯一的本地文件例外：随安装包的操作文档。只认这一个文件，
        // 别处的 file:// 仍然一律拒绝。
        "file" => manual_file().is_some_and(|expected| same_file(url, &expected)),
        "about" => url.as_str() == "about:blank",
        _ => false,
    }
}

/// 随安装包的操作文档（`<安装目录>/docs/manual.html`）。
///
/// 返回**规范化后**的路径，用来和浏览器地址里的路径逐字比较。
fn manual_file() -> Option<PathBuf> {
    crate::deep::extension::runtime::public_docs_dir()
        .map(|dir| dir.join("manual.html"))
        .filter(|path| path.is_file())
        .and_then(|path| path.canonicalize().ok())
}

fn same_file(url: &Url, expected: &Path) -> bool {
    url.to_file_path()
        .ok()
        .and_then(|path| path.canonicalize().ok())
        .is_some_and(|path| path == expected)
}

/// Windows 的 `canonicalize` 会加 `\\?\` 长路径前缀，`Url::from_file_path` 不认。
fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn manual_url() -> Option<Url> {
    Url::from_file_path(plain_path(&manual_file()?)).ok()
}

/// 地址栏输入 → URL。没有写协议的补 `https://`。
fn normalize_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&candidate)
        .map_err(|_| KivaiError::Msg(format!("「{trimmed}」不是一个网址。")))?;
    if !navigation_allowed(&url) {
        return fail("只能打开 http/https 网页。");
    }
    Ok(url)
}

/// 建一个浏览器子 webview。调用方必须已经在 async 命令里（见 [`BrowserRegistry::navigate`]）。
fn create_webview(
    app: &AppHandle,
    inner: Arc<Inner>,
    process_id: String,
    tab_id: String,
    url: Url,
    bounds: Bounds,
) -> Result<Webview> {
    let window = app.get_window(MAIN_LABEL).ok_or_else(|| {
        KivaiError::Msg("主窗口不见了，打不开浏览器页面。".into())
    })?;

    let app_load = app.clone();
    let inner_load = inner.clone();
    let pid_load = process_id.clone();
    let tid_load = tab_id.clone();

    let app_title = app.clone();
    let inner_title = inner.clone();
    let pid_title = process_id.clone();
    let tid_title = tab_id.clone();

    let app_popup = app.clone();
    let pid_popup = process_id.clone();

    let builder = WebviewBuilder::new(tab_label(&tab_id), WebviewUrl::External(url))
        // 主闸：页面里的链接、重定向、脚本导航都从这里过。
        .on_navigation(|candidate: &Url| navigation_allowed(candidate))
        // 页面里的 `window.open` / `target="_blank"` 一律在同一个浏览器工具里
        // 新开一个标签页（用户 2026-12-12 定）。系统默认浏览器只有地址栏那个
        // 「在系统浏览器中打开」一条路。不受控的第二个 webview 永远不产生。
        .on_new_window(move |requested, _features| {
            open_popup_tab(&app_popup, &pid_popup, &requested);
            NewWindowResponse::Deny
        })
        .on_page_load(move |webview, payload| {
            on_page_load(
                &app_load, &inner_load, &pid_load, &tid_load, &webview, payload,
            );
        })
        .on_document_title_changed(move |_webview, title| {
            let info = with_tab(&inner_title, &pid_title, &tid_title, |tab| {
                tab.title = title;
                tab.info()
            });
            if let Some(info) = info {
                emit_state(&app_title, &pid_title, &info);
            }
        });

    let webview = window
        .add_child(
            builder,
            Position::Logical(LogicalPosition::new(bounds.x, bounds.y)),
            Size::Logical(LogicalSize::new(bounds.width, bounds.height)),
        )
        .map_err(|e| KivaiError::Msg(format!("打不开浏览器页面：{e}")))?;

    // 先藏起来，等 navigate 把 webview 记进标签、按可见性同步之后再决定
    // 要不要 show（`sync_visibility_inner`）。别在这里等加载完成：那一等
    // 页面就成了「整页下完才露面」，慢站能一直空着，而且隐藏期间 WebView2
    // 会节流渲染和计时器，反而更慢（用户 2026-12-18 报「比系统浏览器慢」）。
    let _ = webview.hide();
    Ok(webview)
}

fn on_page_load(
    app: &AppHandle,
    inner: &Inner,
    process_id: &str,
    tab_id: &str,
    webview: &Webview,
    payload: PageLoadPayload<'_>,
) {
    let final_url = payload.url().clone();
    match payload.event() {
        PageLoadEvent::Started => {
            let info = with_tab(inner, process_id, tab_id, |tab| {
                tab.loading = true;
                tab.info()
            });
            if let Some(info) = info {
                emit_state(app, process_id, &info);
            }
        }
        PageLoadEvent::Finished => {
            // 兜底：`on_navigation` 是主闸，但服务端重定向不保证每次都经过它。
            if !navigation_allowed(&final_url) {
                let _ = webview.hide();
                let info = with_tab(inner, process_id, tab_id, |tab| {
                    tab.loading = false;
                    tab.loaded = false;
                    tab.info()
                });
                if let Some(info) = info {
                    emit_state(app, process_id, &info);
                }
                return;
            }
            // 占位地址不算打开过页面。
            if final_url.scheme() == "about" {
                return;
            }
            let info = with_tab(inner, process_id, tab_id, |tab| {
                tab.loading = false;
                if !tab.self_nav && tab.url.as_ref() != Some(&final_url) {
                    // 站点自己跳的（或服务端重定向的最终地址）：旧地址入 back。
                    // 重定向链只在这里提交一次最终地址，不会把每一跳都塞进历史。
                    if let Some(prev) = tab.url.replace(final_url.clone()) {
                        tab.back.push(prev);
                    }
                    tab.forward.clear();
                } else {
                    tab.url = Some(final_url.clone());
                }
                tab.self_nav = false;
                tab.loaded = true;
                tab.info()
            });
            if let Some(info) = info {
                emit_state(app, process_id, &info);
            }
            sync_visibility_inner(inner, process_id);
        }
    }
}

/// `window.open` / `target="_blank"`：在**同一个浏览器工具里新开一个标签页**
/// 并打开目标地址（用户 2026-12-12 定）。系统默认浏览器只留地址栏那个
/// 「在系统浏览器中打开」一条路，这里不再把弹窗交给它。
///
/// 回调线程里不能直接 `add_child`（见 [`BrowserRegistry::navigate`] 的注释），
/// 所以这里只做地址过滤；建标签和导航都扔进异步运行时。只认 http(s)，别的
/// 协议（mailto:、`about:` 等）静默拒绝。
fn open_popup_tab(app: &AppHandle, process_id: &str, url: &Url) {
    if !matches!(url.scheme(), "http" | "https") || !navigation_allowed(url) {
        return;
    }
    let app = app.clone();
    let process_id = process_id.to_string();
    let target = url.to_string();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        // 超过 MAX_TABS 时 `open_tab` 会报错：页面里的 `window.open` 没有可以
        // 回话的通道，这里静默放弃，等用户关掉一个标签页再点。
        let Ok(tab) = state.browsers.open_tab(&process_id) else {
            return;
        };
        let _ = state
            .browsers
            .navigate(&app, &process_id, &tab.tab_id, &target)
            .await;
    });
}

// ─────────────────────────── 页面只读 ───────────────────────────

#[async_trait::async_trait]
impl PageSource for BrowserRegistry {
    /// 用户最后在用的那个浏览器的**活动标签**。只读，只在用户明确要求时被调用。
    async fn current_page(&self) -> std::result::Result<PageSnapshot, ToolFailure> {
        let webview = {
            let table = self
                .inner
                .processes
                .lock()
                .map_err(|_| ToolFailure::failed("浏览器状态被破坏了，请重启 Kivai。"))?;
            let mut best: Option<&BrowserProcess> = None;
            for process in table.values() {
                if process.active.is_none() {
                    continue;
                }
                if best.map(|b| process.focus_seq >= b.focus_seq).unwrap_or(true) {
                    best = Some(process);
                }
            }
            let Some(process) = best else {
                return Err(ToolFailure::failed("现在没有打开的网页。"));
            };
            let tab = process
                .active
                .as_ref()
                .and_then(|id| process.tabs.iter().find(|t| &t.tab_id == id))
                .ok_or_else(|| ToolFailure::failed("现在没有打开的网页。"))?;
            if !tab.loaded {
                return Err(ToolFailure::failed("当前标签页还没有加载完成。"));
            }
            let Some(url) = tab.url.as_ref() else {
                return Err(ToolFailure::failed("现在没有打开的网页。"));
            };
            if !matches!(url.scheme(), "http" | "https") {
                return Err(ToolFailure::failed("当前页面不是一个网页地址。"));
            }
            let Some(webview) = tab.webview.clone() else {
                return Err(ToolFailure::failed("现在没有打开的网页。"));
            };
            webview
        };

        let raw = read_raw_page(webview).await?;

        #[derive(Deserialize)]
        struct RawPage {
            url: String,
            title: String,
            text: String,
        }

        let page: RawPage = serde_json::from_str(&raw)
            .map_err(|e| ToolFailure::failed(format!("读回来的页面不是一个对象：{e}")))?;
        let scheme = Url::parse(&page.url).ok().map(|u| u.scheme().to_string());
        if !matches!(scheme.as_deref(), Some("http") | Some("https")) {
            return Err(ToolFailure::failed(
                "现在打开的页面不是网页（没有 http/https 地址）。",
            ));
        }
        let (text, truncated) = truncate_text(&page.text, PAGE_TEXT_LIMIT);
        Ok(PageSnapshot {
            url: page.url,
            title: page.title,
            text,
            truncated,
        })
    }
}

// ─────────────────────────── 模型驱动（仅完全权限） ───────────────────────────

/// 把注册表的错误翻成工具错误。两者都只是「一句给人看的话」。
fn browser_err(e: KivaiError) -> ToolFailure {
    ToolFailure::failed(e.to_string())
}

fn nav_text(info: &BrowserTabInfo) -> String {
    let title = if info.title.trim().is_empty() {
        "（无标题）"
    } else {
        info.title.trim()
    };
    let url = info.url.as_deref().unwrap_or("（空白页）");
    let state = if info.loading {
        "正在加载"
    } else if info.loaded {
        "已加载"
    } else {
        "准备中"
    };
    format!(
        "浏览器标签 {} 现在是「{title}」：{url}（{state}）。\n\
         ⚠️ 这个动作不会把页面内容交给你。要看文字仍然用 `kivai_read_page`，\
         并且仍然只在用户明确要求时才行。",
        info.tab_id
    )
}

fn tabs_text(info: &BrowserTabsInfo) -> String {
    if info.tabs.is_empty() {
        return "浏览器里现在没有标签页。".to_string();
    }
    let mut out = String::from("浏览器标签页：\n");
    for tab in &info.tabs {
        let mark = if info.active_tab_id.as_deref() == Some(tab.tab_id.as_str()) {
            "●"
        } else {
            "○"
        };
        let title = if tab.title.trim().is_empty() {
            "（无标题）"
        } else {
            tab.title.trim()
        };
        let url = tab.url.as_deref().unwrap_or("（空白页）");
        out.push_str(&format!(
            "- {mark} {}  标题：{title}  地址：{url}\n",
            tab.tab_id
        ));
    }
    out.push_str("\n带 ● 的是当前活动标签。switch_tab / close_tab 用上面列出的 tab_id。");
    out
}

#[async_trait::async_trait]
impl BrowserControl for BrowserRegistry {
    /// 只驱动**已经存在**的浏览器工具进程。它自己不创建界面：没有进程时直接
    /// 让模型去请用户打开浏览器，而不是偷偷在后台弹一个用户没要求的窗口。
    async fn control_browser(
        &self,
        action: BrowserAction,
    ) -> std::result::Result<String, ToolFailure> {
        let app = self.app_handle()?;

        /// 当前活动标签；没有就给一句模型能转述给用户的话。
        fn active_tab(reg: &BrowserRegistry) -> std::result::Result<(String, String), ToolFailure> {
            let (process_id, active) = reg.focused_process()?;
            let tab_id = active.ok_or_else(|| {
                ToolFailure::failed(
                    "浏览器里还没有标签页。先用 action=\"open\" 或 \"new_tab\" 打开一个。",
                )
            })?;
            Ok((process_id, tab_id))
        }

        match action {
            BrowserAction::ListTabs => {
                let (process_id, _) = self.focused_process()?;
                let info = self.list_tabs(&process_id, app).map_err(browser_err)?;
                Ok(tabs_text(&info))
            }
            BrowserAction::OpenUrl { url } => {
                let (process_id, active) = self.focused_process()?;
                let tab_id = match active {
                    Some(id) => id,
                    // 进程在、但还没有标签（极少数：界面刚起来）。建一个再导航。
                    None => self.open_tab(&process_id).map_err(browser_err)?.tab_id,
                };
                let info = self
                    .navigate(app, &process_id, &tab_id, &url)
                    .await
                    .map_err(browser_err)?;
                Ok(nav_text(&info))
            }
            BrowserAction::NewTab { url } => {
                let (process_id, _) = self.focused_process()?;
                let tab = self.open_tab(&process_id).map_err(browser_err)?;
                match url {
                    Some(url) => {
                        let info = self
                            .navigate(app, &process_id, &tab.tab_id, &url)
                            .await
                            .map_err(browser_err)?;
                        Ok(nav_text(&info))
                    }
                    None => Ok(format!("已在浏览器里新建空白标签页 {}。", tab.tab_id)),
                }
            }
            BrowserAction::Back => {
                let (process_id, tab_id) = active_tab(self)?;
                let info = self
                    .back(app, &process_id, &tab_id)
                    .map_err(browser_err)?;
                Ok(nav_text(&info))
            }
            BrowserAction::Forward => {
                let (process_id, tab_id) = active_tab(self)?;
                let info = self
                    .forward(app, &process_id, &tab_id)
                    .map_err(browser_err)?;
                Ok(nav_text(&info))
            }
            BrowserAction::Reload => {
                let (process_id, tab_id) = active_tab(self)?;
                let info = self
                    .reload(app, &process_id, &tab_id)
                    .map_err(browser_err)?;
                Ok(nav_text(&info))
            }
            BrowserAction::SwitchTab { tab_id } => {
                let (process_id, _) = self.focused_process()?;
                self.set_active(&process_id, Some(&tab_id))
                    .map_err(browser_err)?;
                let info = self.list_tabs(&process_id, app).map_err(browser_err)?;
                Ok(tabs_text(&info))
            }
            BrowserAction::CloseTab { tab_id } => {
                let (process_id, _) = self.focused_process()?;
                let info = self.close_tab(&process_id, &tab_id).map_err(browser_err)?;
                Ok(tabs_text(&info))
            }
        }
    }
}

fn truncate_text(s: &str, max: usize) -> (String, bool) {
    if s.chars().count() <= max {
        (s.to_string(), false)
    } else {
        (s.chars().take(max).collect(), true)
    }
}

type PageResult = std::result::Result<String, String>;
type PageSender = tokio::sync::oneshot::Sender<PageResult>;

/// 让 WebView2 跑一段固定脚本，把结果（JSON 文本）拿回来。
///
/// - 只读：脚本不点、不输、不导航；
/// - `with_webview` 会投递到主线程并等结果，所以放进 `spawn_blocking`，
///   主线程万一卡住只卡一个阻塞线程，不会把 async worker 一起拖住；
/// - `ExecuteScript` 本身是异步完成回调，不阻塞主线程。
#[cfg(windows)]
async fn read_raw_page(webview: Webview) -> std::result::Result<String, ToolFailure> {
    let (tx, rx) = tokio::sync::oneshot::channel::<PageResult>();
    let slot: Arc<Mutex<Option<PageSender>>> = Arc::new(Mutex::new(Some(tx)));

    let slot_main = slot.clone();
    let task = tokio::task::spawn_blocking(move || {
        let result = webview.with_webview(move |platform| {
            let controller = platform.controller();
            // SAFETY: 这是 WebView2 控制器取 CoreWebView2 的标准调用；控制器由
            // 刚才那次 `with_webview` 拿到的平台视图持有，调用期间一直活着。
            let core = unsafe { controller.CoreWebView2() };
            let core = match core {
                Ok(core) => core,
                Err(e) => {
                    send_page_error(&slot_main, format!("读不到页面：{e}"));
                    return;
                }
            };
            let slot_handler = slot_main.clone();
            let handler = webview2_com::ExecuteScriptCompletedHandler::create(Box::new(
                move |hr: windows_core::Result<()>,
                      json: String|
                      -> windows_core::Result<()> {
                    let outcome = match hr {
                        Ok(()) => Ok(json),
                        Err(e) => Err(format!("读页面时出错：{e}")),
                    };
                    if let Ok(mut slot) = slot_handler.lock()
                        && let Some(tx) = slot.take()
                    {
                        let _ = tx.send(outcome);
                    }
                    Ok(())
                },
            ));
            let script = windows_core::HSTRING::from(READ_SCRIPT);
            // SAFETY: `script` 与 `handler` 都是这次调用期间的局部变量，绑定对象
            // 会在调用返回后才可能被释放。
            if let Err(e) = unsafe { core.ExecuteScript(&script, &handler) } {
                send_page_error(&slot_main, format!("读页面时出错：{e}"));
            }
        });
        if let Err(e) = result {
            send_page_error(&slot, format!("读不到页面：{e}"));
        }
    });

    let _ = task.await;
    match tokio::time::timeout(READ_TIMEOUT, rx).await {
        Ok(Ok(Ok(json))) => Ok(json),
        Ok(Ok(Err(msg))) => Err(ToolFailure::failed(msg)),
        Ok(Err(_)) => Err(ToolFailure::failed("读页面时连接断了。")),
        Err(_) => Err(ToolFailure::failed("读页面超时了（3 秒）。")),
    }
}

#[cfg(not(windows))]
async fn read_raw_page(_webview: Webview) -> std::result::Result<String, ToolFailure> {
    Err(ToolFailure::failed("只有 Windows 支持读取浏览器页面。"))
}

fn send_page_error(slot: &Arc<Mutex<Option<PageSender>>>, msg: String) {
    if let Ok(mut guard) = slot.lock()
        && let Some(tx) = guard.take()
    {
        let _ = tx.send(Err(msg));
    }
}

// ─────────────────────────── 命令 ───────────────────────────
//
// 准入是同一句话：**主 webview** + **一个内置的浏览器进程**。少了任何一条，
// 「工具能不能碰浏览器」就又变成要靠别处检查的问题了。

#[tauri::command]
pub async fn browser_tab_open(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
) -> Result<BrowserTabInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.open_tab(&process_id)
}

#[tauri::command]
pub async fn browser_tab_list(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
) -> Result<BrowserTabsInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.list_tabs(&process_id, &app)
}

#[tauri::command]
pub async fn browser_tab_close(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: String,
) -> Result<BrowserTabsInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.close_tab(&process_id, &tab_id)
}

#[tauri::command]
pub async fn browser_set_active(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: Option<String>,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.set_active(&process_id, tab_id.as_deref())
}

#[tauri::command]
pub async fn browser_set_visible(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    visible: bool,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.set_visible(&process_id, visible)
}

#[tauri::command]
pub async fn browser_hide_all(webview: Webview, state: State<'_, AppState>) -> Result<()> {
    host::require_main_webview(&webview)?;
    state.browsers.hide_all();
    Ok(())
}

#[tauri::command]
pub async fn browser_set_bounds(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.set_bounds(&process_id, x, y, width, height)
}

#[tauri::command]
pub async fn browser_navigate(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: String,
    url: String,
) -> Result<BrowserTabInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state
        .browsers
        .navigate(&app, &process_id, &tab_id, &url)
        .await
}

#[tauri::command]
pub async fn browser_back(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: String,
) -> Result<BrowserTabInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.back(&app, &process_id, &tab_id)
}

#[tauri::command]
pub async fn browser_forward(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: String,
) -> Result<BrowserTabInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.forward(&app, &process_id, &tab_id)
}

#[tauri::command]
pub async fn browser_reload(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: String,
) -> Result<BrowserTabInfo> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.reload(&app, &process_id, &tab_id)
}

#[tauri::command]
pub async fn browser_open_external(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: String,
    tab_id: String,
) -> Result<()> {
    host::require_main_webview(&webview)?;
    host::require_browser_host(&state, &process_id)?;
    state.browsers.open_external(&process_id, &tab_id)
}

/// 随安装包的操作文档地址。标题栏「操作文档」把它交给浏览器工具打开。
///
/// 地址由后端给：前端不拼安装路径，文档缺失时也能给出明确错误。
#[tauri::command]
pub async fn user_manual_url(webview: Webview) -> Result<String> {
    host::require_main_webview(&webview)?;
    manual_url()
        .map(|url| url.to_string())
        .ok_or_else(|| KivaiError::Msg("找不到随包的操作文档，请重新安装 Kivai。".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_and_https_are_allowed() {
        for ok in ["https://example.com/", "http://example.com/a?b=c"] {
            assert!(navigation_allowed(&Url::parse(ok).unwrap()), "{ok}");
        }
        for bad in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "data:text/html,hi",
            "tauri://localhost/index.html",
            "https://tauri.localhost/",
            "https://kivai-ext.localhost/",
        ] {
            assert!(
                !navigation_allowed(&Url::parse(bad).unwrap()),
                "{bad} 不该被放行"
            );
        }
        assert!(navigation_allowed(&Url::parse("about:blank").unwrap()));
        assert!(!navigation_allowed(&Url::parse("about:config").unwrap()));
    }

    /// 本地文件只放行那一个操作文档，同目录的别的文件也不行。
    #[test]
    fn only_the_manual_is_a_local_file_exception() {
        let dir = std::env::temp_dir().join(format!("kivai-manual-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("manual.html");
        std::fs::write(&file, "<!doctype html>").unwrap();
        let expected = file.canonicalize().unwrap();
        let url = Url::from_file_path(plain_path(&expected)).unwrap();
        assert!(same_file(&url, &expected));

        let other = dir.join("other.html");
        std::fs::write(&other, "x").unwrap();
        let other_url = Url::from_file_path(plain_path(&other.canonicalize().unwrap())).unwrap();
        assert!(!same_file(&other_url, &expected));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 普通的本地开发站点不是 Tauri 的 local origin，照常能开。
    #[test]
    fn plain_localhost_dev_sites_stay_open() {
        for ok in ["http://127.0.0.1:3000/", "http://localhost:8000/"] {
            assert!(navigation_allowed(&Url::parse(ok).unwrap()), "{}", ok);
        }
    }

    #[test]
    fn a_bare_host_gets_https() {
        let url = normalize_url("example.com/a?b=c").unwrap();
        assert_eq!(url.as_str(), "https://example.com/a?b=c");
    }

    #[test]
    fn a_script_scheme_is_not_a_url() {
        assert!(normalize_url("javascript:alert(1)").is_err());
        assert!(normalize_url("file:///C:/x").is_err());
        assert!(normalize_url("tauri://localhost").is_err());
    }

    #[test]
    fn a_bad_bounds_is_refused() {
        assert!(Bounds::new(0.0, 0.0, 100.0, 100.0).is_ok());
        assert!(Bounds::new(f64::NAN, 0.0, 100.0, 100.0).is_err());
        assert!(Bounds::new(0.0, 0.0, 0.0, 100.0).is_err());
        assert!(Bounds::new(0.0, 0.0, 100.0, 0.0).is_err());
    }

    #[test]
    fn truncation_says_it_truncated() {
        let (text, cut) = truncate_text(&"a".repeat(10), 4);
        assert_eq!(text, "aaaa");
        assert!(cut);
        let (text, cut) = truncate_text("abc", 4);
        assert_eq!(text, "abc");
        assert!(!cut);
    }
}
