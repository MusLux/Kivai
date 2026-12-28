//! 小对话浮窗（用户 2026-12-21 定）。
//!
//! 浮窗是一个独立的 Tauri 窗口（label 固定为 `chat-float`），页面还是同一份
//! 前端，靠地址里的 `?float=1&session=<会话 id>` 进到简化版对话界面。
//!
//! 几条硬约束：
//! - **同时只有一个**：已经开着就把它叫到前面并切到指定会话，不另建第二个；
//! - **主窗口关到托盘 / 最小化都不影响它**：它不参与 `on_window_event` 里
//!   「关窗 = 藏到托盘」那条逻辑（见 `lib.rs`），自己收到关闭就是真的关；
//! - **只有主程序退出或点「在主窗口中打开」才会退出**：退出走 `app.exit(0)`，
//!   系统会一起收掉；「在主窗口中打开」走这里的 `close_float_to_main`。

use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

/// 浮窗的窗口 label。前端也认这个名字（`src/lib/chatBridge.ts`）。
pub const FLOAT_LABEL: &str = "chat-float";

/// 浮窗已经开着、又被要求打开另一条会话时，发给浮窗的切换事件。
pub const SET_SESSION_EVENT: &str = "chat-float-set-session";

/// 浮窗被关掉时发给主窗口的事件（前端 `EV_FLOAT_CLOSED`）。主窗口收到后
/// 才把浮窗占着的那条空白新会话按原逻辑收掉（用户 2026-12-21 定）。
/// 载荷是「主窗口打开浮窗后要选中的会话」：`Some(id)` = 点的是「在主窗口中
/// 打开」，主窗口要切到这条会话；`None` = 直接退出浮窗，不动主窗口。
pub const CLOSED_EVENT: &str = "kivai-chat-bridge:float-closed";

/// `close_float_to_main` 在关窗之前记下要主窗口选中的会话，等窗口真正
/// `Destroyed` 时由 `lib.rs` 取走、随 `CLOSED_EVENT` 发给主窗口。
static PENDING_MAIN_SESSION: Mutex<Option<String>> = Mutex::new(None);

/// 取走并清空「关窗后主窗口要选中的会话」（只在窗口销毁时调一次）。
pub fn take_pending_main_session() -> Option<String> {
    PENDING_MAIN_SESSION
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
}

/// 关窗之前把「要主窗口选中的会话」记下来（`None` = 不切主窗口）。
fn set_pending_main_session(session: Option<String>) {
    if let Ok(mut guard) = PENDING_MAIN_SESSION.lock() {
        *guard = session;
    }
}

/// 会话 id 放进 URL query 前的转义。id 本身是库生成的短 id，按保守写法处理。
fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 点浮窗上的「在主窗口中打开」：关掉浮窗，把主窗口叫回来，并让主窗口
/// 切到浮窗刚才显示的那条会话（用户 2026-12-21 定）。
#[tauri::command]
pub async fn close_float_to_main(app: AppHandle, session_id: Option<String>) {
    set_pending_main_session(session_id);
    if let Some(window) = app.get_webview_window(FLOAT_LABEL) {
        let _ = window.close();
    }
    crate::show_main_window(&app);
}

/// 点浮窗上的「退出对话浮窗」：只关浮窗，不打开/聚焦主窗口，也不碰主窗口
/// 当前选中的会话（用户 2026-12-21 定）。
#[tauri::command]
pub async fn close_chat_float(app: AppHandle) {
    set_pending_main_session(None);
    if let Some(window) = app.get_webview_window(FLOAT_LABEL) {
        let _ = window.close();
    }
}

/// 打开小对话浮窗并显示指定会话；已经开着就聚焦它并切过去。
///
/// **必须是 async 命令**：Windows 上同步命令跑在主线程里，而建 WebView2 窗口
/// 要等主线程把窗口事件处理完才返回——同步写会把自己堵死（点了按钮整个程序
/// 卡死、关不掉，用户 2026-12-21 碰到）。异步命令在独立线程跑，和扩展工具
/// 窗口（`deep::extension::host::open_extension_window`）同一条路。
#[tauri::command]
pub async fn open_chat_float(app: AppHandle, session_id: String) -> Result<(), String> {
    // 清掉上一次关窗可能留下的「要选中的会话」，正常打开不需要切主窗口。
    set_pending_main_session(None);
    if let Some(window) = app.get_webview_window(FLOAT_LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        // 每次点「在对话浮窗中打开」都恢复默认置顶（用户 2026-12-21 定）：
        // 手动取消置顶只在这次浮窗还开着时有效，再点一次主窗口按钮就重新
        // 置顶；前端收到下面的切换事件后会重读置顶状态回填图钉。
        let _ = window.set_always_on_top(true);
        // 浮窗可能已经开着、停在别的会话上：让前端自己切到这次要的会话。
        let _ = app.emit_to(FLOAT_LABEL, SET_SESSION_EVENT, &session_id);
        return Ok(());
    }

    let url = format!("index.html?float=1&session={}", encode_component(&session_id));
    WebviewWindowBuilder::new(&app, FLOAT_LABEL, WebviewUrl::App(url.into()))
        .title("Kivai 对话")
        .inner_size(380.0, 580.0)
        .min_inner_size(300.0, 360.0)
        .decorations(false)
        .resizable(true)
        // 不进任务栏、不在 Alt+Tab 里单列：它是 Kivai 自己的附属浮窗，
        // 不是另一个独立应用窗口（用户 2026-12-21 定）。
        .skip_taskbar(true)
        // 无边框窗口加一圈细边和 Win11 圆角，看起来才像浮在桌面上的小卡片。
        .shadow(true)
        // 默认置顶（用户 2026-12-21 定）：点「在对话浮窗中打开」出来的浮窗
        // 一出现就在最上面；用户之后仍可用左上角图钉取消/恢复。
        .always_on_top(true)
        .center()
        .build()
        .map(|_| ())
        .map_err(|e| format!("小对话浮窗打不开：{e}"))
}
