//! Kivai（开元）—— 友好的 AI 界面交互工具。
//!
//! 模块划分：
//! - `domain`    前后端共享的数据类型
//! - `db`        SQLite 存储
//! - `dpapi`     Windows 凭据加密（存 API Key）
//! - `provider`  模型接入（Ollama 原生 / OpenAI 兼容）
//! - `memory`    记忆的抽取、去重、注入
//! - `chat_capability` 模型能不能聊天的本地结论（只记真的发过请求的，不做探测）
//! - `turn`      一轮对话的「准备」与「收尾」（基础对话和深度AI 共用）
//! - `commands`  暴露给前端的命令
//! - `state`     全局状态
//! - `deep`      深度AI —— 与基础功能在框架上分开，见那个模块的文档
//! - `web`       联网 —— **基础功能**。深度AI 关着时是「先查再答」的预检索，
//!               开着时是深度循环里的两个工具；搜索/抓取/提炼/闸门只有这一份。

mod attachment;
mod browser;
mod cache_stats;
mod capture;
mod chat_capability;
mod chat_float;
mod commands;
mod compact;
mod compact_slim;
mod context_budget;
mod db;
mod deep;
mod domain;
// 文档（PDF / PPTX / DOCX）的本地文字抽取。附件和 `kivai_read_file` 共用这一份，
// 多协议接入没有统一的 document 通道，只能自己抽。
mod document;
mod agent;
mod tools;
mod workspace;
mod dpapi;
mod error;
mod embedding;
mod environment;
mod context_snapshot;
mod memory;
mod media;
mod model_config;
mod notify;
mod ocr;
mod ops;
mod permission;
mod plan;
mod process_job;
mod project_docs;
mod project_memory;
mod prompt_layout;
mod provider;
mod provider_catalog;
mod relay;
mod replay_policy;
mod speech;
mod terminal;
// 文本文件的编码识别。读文件、grep、文本附件共用这一份——三处以前各写各的
// （UTF-8 lossy / UTF-8→GB18030 / 只认严格 UTF-8），同一份字节会得到三种结果。
mod text_encoding;
mod tokens;
mod tool_replay;
mod tray;
mod turn;
mod vector_cache;
mod voice;
mod web;

mod state;
mod stream_segments;
mod subagent_reports;

// 打真实模型的测试，默认全部 #[ignore]，不影响 cargo test 的常规结果。
#[cfg(test)]
mod live_tests;

use state::AppState;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, LogicalSize, Manager, WindowEvent};

/// 用户点了「退出 Kivai」之后置位。
///
/// 平时窗口收到 `CloseRequested` 只做一件事：藏起来。只有这个标记立起来之后，
/// 关闭才被真正放行——否则 `app.exit(0)` 触发的关闭也会被同一段逻辑拦下，
/// 程序永远退不掉。
pub(crate) static QUITTING: AtomicBool = AtomicBool::new(false);

/// 窗口状态文件名。换这个名字等于让旧尺寸失效一次（见插件注册处的说明）。
const WINDOW_STATE_FILE: &str = ".window-state-v3.json";

/// 第一次打开时的默认窗口比例，按屏幕**工作区**等比缩放。
///
/// 比例锚定在用户这台机器的 1440×852 工作区（2880×1800、200% 缩放）：
/// 在那里打开正好是 1200×800，也就是刚调好的宽度、高度又压低了 20px。
/// 其他分辨率沿用同一比例，小屏不会顶出去，大屏也不会还是原来那个小窗。
///
/// 分子分母都写死，不读「参考屏幕」——参考值只是一次性换算出来的常量，
/// 运行时只和工作区相乘。
const WINDOW_WIDTH_RATIO: f64 = 1200.0 / 1440.0;
const WINDOW_HEIGHT_RATIO: f64 = 800.0 / 852.0;

/// 第一次打开时按当前屏幕的工作区算一个默认尺寸。
///
/// `tauri.conf.json` 里的宽高只是拿不到显示器信息时的兜底。
/// 只在没有窗口状态文件时生效：用户拖过大小之后，尺寸该由插件恢复，
/// 不能每次启动都被这里按屏幕改回去。
fn fit_default_window(app: &tauri::App) {
    let Ok(dir) = app.path().app_config_dir() else {
        return;
    };
    if dir.join(WINDOW_STATE_FILE).exists() {
        return;
    }
    let Some(window) = app.get_window("main") else {
        return;
    };
    // 拿不到显示器就保留配置里的 1200×820，不拦启动。
    let Some(monitor) = window.current_monitor().ok().flatten() else {
        return;
    };

    // 配置和 `LogicalSize` 都是逻辑像素，显示器工作区给的是物理像素。
    let scale = monitor.scale_factor();
    let work = monitor.work_area().size;
    let work_w = work.width as f64 / scale;
    let work_h = work.height as f64 / scale;

    let width = work_w * WINDOW_WIDTH_RATIO;
    let height = work_h * WINDOW_HEIGHT_RATIO;

    if window
        .set_size(LogicalSize::new(width.round(), height.round()))
        .is_ok()
    {
        let _ = window.center();
    }
}

/// 把主窗口从托盘里叫回来。
///
/// 用 `get_window` 而不是 `get_webview_window`：浏览器工具一旦创建过子 webview，
/// 这个窗口就不再是「只有一个 webview 的 WebviewWindow」了，`is_webview_window`
/// 会变成 `false`，`get_webview_window` 也就查不到它（`browser` 模块顶上有说明）。
pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 单实例**必须第一个注册**（插件自己的要求）。窗口藏到托盘后，用户
        // 再双击桌面图标时，第二个进程会把参数转给这里，然后自己退出。
        // 我们只做一件事：把已有窗口叫回来。
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        // opener 那个插件 2026-10-16 删掉了：没人用它。深度AI 的 `kivai_open`
        // 刻意绕开它（那个插件要取全局状态、插件没注册就 panic，而本项目的
        // release profile 是 `panic = "abort"`），前端也没有一处调它。
        // 留着的代价是白挂一条 `opener:default` 权限和一份依赖。
        .plugin(tauri_plugin_dialog::init())
        // 完成提醒只在 Rust 侧调用（见 `notify.rs`），不暴露给前端。
        .plugin(tauri_plugin_notification::init())
        // 工具窗口的静态资源协议。只服务当前窗口对应包的 `ui/`，
        // 见 `deep::extension::host`。注册必须在 setup 之前。
        .register_uri_scheme_protocol(deep::extension::host::SCHEME, |ctx, request| {
            deep::extension::host::serve(ctx, request)
        })
        // 窗口大小记忆：只存/恢复尺寸和最大化状态。位置刻意不记——换显示器
        // 或改分辨率之后，旧坐标会把窗口放到屏幕外，用户找不到它。
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // 2026-11-05 起首次打开按屏幕工作区算默认尺寸（见
                // `fit_default_window`）。插件会优先恢复旧状态文件里的尺寸，
                // 老文件轮不到新逻辑；换一个文件名等于让旧尺寸失效一次，这次
                // 启动就按新规则来。用户之后自己拖出来的大小照旧记住（写进
                // 新文件），只丢这一次旧尺寸。
                .with_filename(WINDOW_STATE_FILE)
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED,
                )
                .build(),
        )
        // 关窗口 = 藏到托盘，不退出进程。真正的退出只有 `quit_app`（以及它
        // 对应的托盘/标题栏菜单项）。
        .on_window_event(|window, event| {
            // Windows 上 WebView2 跟无边框窗口改尺寸会慢半拍：一次拖动里 WM_SIZE
            // 来得很快，还没处理完的 SetBounds 又排上新的，画面就追不上鼠标，
            // 新露出来的区域先透着黑底——也就是用户看到的拉伸残影（2026-11-04）。
            // 这里在两个尺寸事件之间让出一下，给 WebView2 消化的机会；这是
            // tauri#6322 里验证过的写法，请求 1ns 就够了。sleep 有睡过头的
            // 可能，但只发生在改窗口尺寸这一小段时间，代价可以接受。
            if matches!(event, WindowEvent::Resized(_)) {
                std::thread::sleep(std::time::Duration::from_nanos(1));
            }

            // 工具窗口的 ❌ 是真的关：它们没有托盘那一半，而且窗口开着本身
            // 就是「模型可以用这些动作」的判据（`requires_window`）。关的时候
            // 顺手收回登记，避免下一轮工具表里还挂着一个已经不存在的窗口。
            if window.label().starts_with(deep::extension::host::LABEL_PREFIX) {
                match event {
                    WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed => {
                        let app = window.app_handle();
                        if let Some(state) = app.try_state::<AppState>() {
                            deep::extension::host::forget_window(app, &state, window.label());
                        }
                    }
                    _ => {}
                }
                return;
            }
            // 小对话浮窗没有托盘那一半：它的关闭就是真的关（点浮窗上的
            // 「在主窗口中打开」也走关窗）。主窗口藏到托盘/最小化都不碰它。
            // 窗口真正销毁时告诉主窗口一声：它占着的空白新会话该按原逻辑
            // 收掉了（主窗口没选中就删，选中了就留；用户 2026-12-21 定）。
            if window.label() == chat_float::FLOAT_LABEL {
                if matches!(event, WindowEvent::Destroyed) {
                    // 载荷：点「在主窗口中打开」时是浮窗的会话 id（主窗口要切过去），
                    // 点「退出对话浮窗」/别的方式关窗时是 null（不动主窗口）。
                    let switch_to = chat_float::take_pending_main_session();
                    let _ = window
                        .app_handle()
                        .emit_to("main", chat_float::CLOSED_EVENT, switch_to);
                }
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event
                && !QUITTING.load(Ordering::SeqCst)
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            fit_default_window(app);

            let dir = app
                .path()
                .app_data_dir()
                .map_err(|e| format!("找不到应用数据目录：{e}"))?;
            std::fs::create_dir_all(&dir)?;

            let db_path = dir.join("kivai.db");
            // 数据库文件原来不存在 = 首次安装。更新安装/老用户这里为 false，
            // 工作目录等设置原样沿用，不能被默认值覆盖。
            let fresh_install = !db_path.exists();
            let state = AppState::new(db_path).map_err(|e| e.to_string())?;
            // 读 `models.yml` 并同步进数据库。失败只记日志、不拦启动：
            // 配置文件写坏了应该让人进得去界面改，而不是让应用起不来。
            // 首次启动时这一步把老接入点迁成自定义服务商。
            if let Err(e) = state.with_db(|conn| model_config::ensure_loaded(conn, &state.db_path)) {
                eprintln!("[models] 读取模型配置失败：{e}");
            }
            // 首次安装给一个默认工作目录（「文档\KivaiWorkspace」）。取不到文档目录
            // 就退回用户主目录；建不出来也不拦启动——没有默认值只是回到老行为。
            // 必须在 `app.manage(state)` 之前做完：前端一条命令都不该看到半套设置。
            if fresh_install
                && let Ok(base) = app
                    .path()
                    .document_dir()
                    .or_else(|_| app.path().home_dir())
            {
                let _ = state.with_db(|conn| {
                    deep::settings::install_default_workspace(conn, &base)
                });
            }

            // 子 Agent 的报告文件是中间产物：正常删除会话时当场清，这里补扫
            // 崩溃/外部删库留下的孤儿目录。放在界面起来之前，别让用户看到
            // 上一轮已经没人引用的报告。
            if let Err(e) = state.with_db(|conn| subagent_reports::sweep_orphans(conn)) {
                eprintln!("[子 Agent] 清理过期报告失败：{e}");
            }

            // 随包内置的子 Agent 定义（`builtin/subagents.json`）：每次启动同步一次，
            // 幂等。缺的补种并连到在建项目；已有的刷新内容但保留用户的启停与项目
            // 关联。失败只记日志、不拦启动——清单坏了不该让人进不去界面。
            if let Err(e) = state.with_db(|conn| deep::supervisor::builtin::sync(conn)) {
                eprintln!("[子 Agent] 同步内置定义失败：{e}");
            }

            // 随包默认标题栏（`builtin-titlebar.json`）：只在**全新安装**时
            // 播种一次。版本更新、覆盖安装、卸载重装都不自动重置——用户现有的
            // 标题栏原样保留；想回到默认走「管理组件」里的「恢复默认」。
            //
            // 播下去的是普通标题栏引用，之后用户在「管理组件」里照常改名、
            // 增删、拖动排序；以后发布方改默认值也不会回写老用户。
            if fresh_install {
                let defaults = deep::extension::titlebar_default::load(
                    deep::extension::runtime::install_dir().as_deref(),
                );
                match defaults {
                    Some(defaults) => {
                        if let Err(e) = state.with_db(|conn| {
                            deep::extension::titlebar_default::seed(conn, &defaults)
                        }) {
                            eprintln!("[标题栏] 播种默认标题栏失败：{e}");
                        }
                    }
                    None => eprintln!(
                        "[标题栏] 随包默认标题栏缺失或写坏，跳过播种（标题栏保持原样）。"
                    ),
                }
            }
            // 2026-11-23：MCP 总开关取消，「用不用」只看每台服务器自己的开关。
            // 启动时把老文件里的顶层 `enabled` 一次性消化掉：原来是关的 → 逐台
            // 写成 `enabled: false`，并把本地 MCP 插件的开关也关掉，保留「升级前
            // 全关」的语义。文件读不懂/没有就不新建、不覆盖；失败只记一笔，不拦启动。
            //
            // 只做一次（`meta` 标记）：老插件 `kivai_mcp` 的开关若一直是关的，
            // 不记住就会每次启动都把用户后来打开的服务器再关掉。
            let master_migration_done = state
                .with_db(|conn| db::get_meta(conn, "mcp_master_dropped"))
                .ok()
                .flatten()
                .is_some();
            if !master_migration_done {
                let legacy_mcp_enabled = state
                    .with_db(|conn| {
                        deep::extension::store::plugin_enabled(conn, "kivai_mcp", true)
                    })
                    .unwrap_or(true);
                let mcp_path = deep::mcp::config::path(&state.db_path);
                match deep::mcp::config::migrate_drop_master(&mcp_path, legacy_mcp_enabled) {
                    Ok(migration) => {
                        if migration.was_disabled {
                            let extensions_root = state.extensions_root();
                            let ids = state
                                .with_db(|conn| {
                                    Ok(deep::extension::runtime::mcp_plugin_ids(
                                        conn,
                                        Some(&extensions_root),
                                    )
                                    .unwrap_or_else(|e| {
                                        eprintln!("[mcp] 扫描本地 MCP 插件失败：{e}");
                                        Vec::new()
                                    }))
                                })
                                .unwrap_or_default();
                            for id in ids {
                                if let Err(e) = state.with_db(|conn| {
                                    deep::extension::store::set_plugin_enabled(conn, &id, false)
                                }) {
                                    eprintln!("[mcp] 关掉本地 MCP 插件「{id}」失败：{e}");
                                }
                            }
                        }
                        if let Err(e) = state
                            .with_db(|conn| db::set_meta(conn, "mcp_master_dropped", "1"))
                        {
                            eprintln!("[mcp] 记录总开关迁移完成失败：{e}");
                        }
                    }
                    Err(e) => eprintln!("[mcp] 迁移总开关失败：{e}"),
                }
            }

            // 浏览器注册表要 `AppHandle` 才能发 `browser:state`、懒建子 webview。
            // 命令自带 `AppHandle`，但模型工具那条路（`ToolCtx`）没有，所以在
            // 这里补一次；`AppState::new` 时 `app` 还没建好。
            state.browsers.attach(app.handle().clone());

            // 内置 embedding 模型随安装包放在资源目录的 `embedding/` 下
            // （`tauri.conf.json` 的 `bundle.resources`）。**必须赶在下面任何
            // 后台任务之前**告诉 embedding 层模型在哪：做梦和回填可能在启动时
            // 立刻开跑，那时它们就要解析出这个兜底模型。
            if let Ok(dir) = app.path().resource_dir() {
                crate::embedding::builtin::set_resource_dir(dir.join("embedding"));
            }

            // 日常记忆的月度清理。启动时看一眼距上次够不够 30 天，够了就在后台跑一次。
            //
            // 刻意放在这里是两条理由叠起来的：它**不属于任何一轮对话**（不像记忆
            // 整理有「这轮聊完了」这个时机），而这是个「每次启动看一眼」的活。
            // 也刻意**不看深度AI 开关**——日常记忆是基础功能那层，用户从没开过
            // 深度AI 的话，他的日常记忆一样只增不减。
            memory::spawn_daily_cleanup(state.db.clone());

            // 技能维护：默认关，用户打开后每 10 分钟看一次「到点没有」。
            // 判断和扫盘都在 `deep::curator` 里；这里只负责启动。
            deep::curator::spawn_scheduler(
                app.handle().clone(),
                state.db.clone(),
                state.skills_root(),
            );

            // 启动时先把上次没处理完的操作标记冲一遍，再触发做梦。两者必须是
            // 先后关系：flush 写完的深度条目、清掉的承运行，都是梦境 due 判断和
            // ETL 输入的一部分。原来分别 spawn，实际是并发，dream 可能读在 flush
            // 前面，于是这一批刚冲下去的标记要等下一次触发才被看见。
            //
            // 如果上次退出时回填还没完成，直接把剩下的批次串起来；否则只做一次
            // 条件检查（`spawn_if_enabled` 内部会判断该不该跑）。开关在内部把关。
            let backfilling = state
                .with_db(|conn| Ok(deep::dream::backfill_started_at(conn)))
                .ok()
                .flatten()
                .is_some();
            let db = state.db.clone();
            let http = state.http.clone();
            tauri::async_runtime::spawn(async move {
                // 用 `flush_and_report` 而不是裸 `flush_marks`：启动这趟没有当轮
                // 整理，最终放弃的删除也要写进 digest，不能只躺在 dreams 里。
                deep::flush::flush_and_report(&db, &http).await;
                if backfilling {
                    deep::dream::spawn_backfill(db, http);
                } else {
                    deep::dream::spawn_if_enabled(db, http);
                }
            });

            // 窗口是无边框的（`tauri.conf.json` 里 `decorations: false`），
            // 标题栏整条由前端画（`TitleBar.tsx`）：左边收起/展开侧栏，
            // 右边帮助、关于和三个窗口按钮。所以这里不需要再碰窗口图标。
            app.manage(state);

            // 聊天里的视频预览走 Tauri 的 asset 协议（自带 Range，可拖进度条）。
            // 只放行媒体根；用户指定目录里的产出在 `media_video_path` 里按文件放行。
            commands::allow_media_root(
                app.handle(),
                &app.state::<AppState>().media_root(),
            );

            // 外部任务中转：插件开着才起监听；起完之后把上次进程留下的结果
            // 补投进各自的会话。插件关着就什么都不做——连端口都不开。
            {
                let relay = app.state::<AppState>().relay.clone();
                let on = app
                    .state::<AppState>()
                    .with_db(|conn| {
                        deep::extension::store::plugin_enabled(conn, relay::PLUGIN_ID, false)
                    })
                    .unwrap_or(false);
                if on {
                    let app2 = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = relay.enable(app2).await {
                            eprintln!("[relay] 启动中转失败：{e}");
                        }
                    });
                }
                relay::spawn_ticker(app.handle().clone());
            }

            // 托盘：关掉窗口之后，用户只剩这一个入口能把它叫回来。所以它和
            // 「关窗口只隐藏」是同一件事的两半，缺一个都不能这么干。
            //
            // 菜单只有「显示 / 退出」：托盘不提供「停止生成」。关窗后能看到
            // 橙点和 tooltip，但停止统一回窗口按（Esc 或聊天框里的停止）。
            // 如果以后做了桌面小浮窗，再把停止放进去。
            let show_item = MenuItem::with_id(app, "show", "显示主界面", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 Kivai", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
            let icon = app.default_window_icon().cloned().ok_or_else(|| {
                std::io::Error::other("应用没有默认窗口图标，托盘图标建不起来")
            })?;

            TrayIconBuilder::with_id("main")
                .icon(icon)
                .tooltip("Kivai（开元）")
                .menu(&menu)
                // 左键留给「显示主界面」，右键才弹菜单——和系统里其他托盘
                // 程序一致。不这样设的话左键会先弹菜单，多点一下才能回窗口。
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "quit" => {
                        QUITTING.store(true, Ordering::SeqCst);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // 松开左键时叫回窗口。按下和松开都处理的话，一次点击会
                    // show 两遍（第二遍只是多一次抢焦点，但没必要）。
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } | TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        }
                    ) {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // 模型服务商
            commands::list_endpoints,
            commands::list_provider_catalog,
            commands::reload_model_config,
            commands::save_provider,
            commands::delete_provider,
            commands::fetch_provider_models,
            commands::open_model_config,
            commands::list_models,
            // 会话
            commands::create_session,
            commands::list_sessions,
            commands::discard_blank_sessions,
            commands::load_session,
            commands::delete_session,
            commands::rename_session,
            commands::set_session_pinned,
            commands::clear_session_messages,
            commands::compress_session,
            commands::clear_session_summary,
            commands::set_session_model,
            commands::set_session_thinking,
            // 工具截/读回来的图片。字节在库里，界面按需取缩略图/大图。
            commands::image_thumb,
            commands::image_data,
            // 工具单步展开的完整输出（只给界面看，和上下文管理无关）。
            commands::get_tool_output,
            // 用户往输入框里加附件（选择器/拖拽给路径，粘贴给字节）。
            commands::attach_path,
            commands::attach_bytes,
            // 对话
            commands::send_message,
            commands::abort_generation,
            // 前端 invoke 级失败补一条带 turnMeta 的占位助手消息。
            commands::record_turn_failure,
            // 记忆
            commands::list_memories,
            commands::update_memory,
            commands::delete_memory,
            commands::delete_daily_memories,
            commands::memory_digest,
            commands::cleanup_digest,
            commands::get_daily_retention,
            commands::set_daily_retention,
            // 外部任务中转（插件状态、连接器信息、任务列表）
            relay::commands::relay_info,
            relay::commands::list_relay_tasks,
            relay::commands::list_session_relay_tasks,
            relay::commands::hide_relay_task_from_board,
            relay::commands::hide_finished_relay_tasks_from_board,
            // 其他
            commands::app_info,
            // 真正退出。窗口的 ❌ 只是藏到托盘，见上面的 `on_window_event`。
            commands::quit_app,
            // 小对话浮窗：打开/聚焦、回到主窗口。
            chat_float::open_chat_float,
            chat_float::close_float_to_main,
            chat_float::close_chat_float,
            // 联网设置（提炼模型）。联网本身没有「开/关」命令——那是前端每一轮
            // 随消息带过来的 `webEnabled`，和「深度思考」同一种形状。
            web::commands::get_web_state,
            web::commands::set_web_extract,
            web::commands::set_web_source,
            web::commands::set_web_provider_config,
            web::commands::reset_web_provider_config,
            web::commands::test_web_provider,
            // 图像 / 视频 / 配音模型（基础功能那层，和联网一样不跟着深度AI 开关）。
            // 这里只有「选哪个模型」「维护音色」和试音；真正生成是对话模型调内置
            // 工具，不走前端命令。
            media::commands::get_media_state,
            media::commands::get_media_root,
            media::commands::set_media_root,
            media::commands::set_media_model,
            media::commands::set_audio_asr_protocol,
            media::commands::set_speech_protocol,
            // 配音提供方（云端 + 本地插件）与音色配置、试听。试听用当前音色，
            // 不落盘；正式生成仍是对话模型调 `kivai_generate_speech`。
            speech::get_speech_state,
            speech::speech_set_provider,
            speech::speech_set_current,
            speech::speech_save_voice,
            speech::speech_remove_voice,
            speech::speech_rescan,
            speech::speech_clone_voice,
            speech::speech_rename_cloned_voice,
            speech::speech_delete_cloned_voice,
            speech::preview_speech,
            // 视频 / 配音产出落在数据目录的 `media/` 下；「打开」和聊天里内嵌播放
            // 都走这里。路径不能直接交给前端拼 shell 命令，后端会再校验一遍。
            commands::open_media,
            commands::reveal_media,
            commands::reveal_output_path,
            commands::media_audio_data,
            commands::media_video_path,
            commands::save_media_copy,
            // 语音输入：主开关、话筒状态、开始/停止/取消、选提供方。录音只进
            // 内存；本地引擎来自普通扩展插件（`voice` 块 + `voice.input` 授权），
            // 云端是宿主级提供方（AI模型页里的语音模型）。没有可用提供方时
            // 话筒仍然在界面上，只是禁用。
            voice::voice_status,
            voice::voice_rescan,
            voice::voice_set_enabled,
            voice::voice_select_provider,
            voice::voice_start,
            voice::voice_stop,
            voice::voice_cancel,
            voice::voice_test_cloud,
            // 文字识别：提供方选择、重扫和测试。模型可以来自普通扩展插件
            // （`ocr` 块 + `ocr.text` 授权，本机推理），也可以是 AI 模型页里
            // 配好的云端视觉模型（图片会上传到该接入点）。没有总开关。
            ocr::ocr_status,
            ocr::ocr_rescan,
            ocr::ocr_select_provider,
            ocr::ocr_test_image,
            // 深度AI —— 基础功能里知道 deep 存在的地方只有这里和上面那行 `mod deep;`
            // （外加 `memory::long_term_is_live` 和 `turn` 里那几处刻意的例外，
            // 见 `deep/mod.rs` 顶上「和基础功能的边界」）。加深度AI 的命令只需要动
            // 这一段。
            deep::commands::get_deep_state,
            deep::commands::set_deep_enabled,
            deep::commands::set_workspace,
            // 回滚：每次会改文件的工具调用之前由 agent 循环记一份检查点，
            // 聊天里那条「回滚」按消息里的工具调用 id 找它。
            deep::commands::list_checkpoints,
            deep::commands::preview_checkpoint,
            deep::commands::restore_checkpoint,
            deep::commands::set_dreaming,
            deep::commands::set_tool_loading,
            deep::commands::set_parallel,
            // 记忆：embedding 接入点、深度状态、存量回填
            deep::commands::get_embedding_endpoint,
            deep::commands::list_embedding_models,
            deep::commands::save_embedding_endpoint,
            deep::commands::delete_embedding_endpoint,
            deep::commands::get_memory_status,
            deep::commands::start_memory_backfill,
            // 三档权限（仅可查看 / 默认权限 / 完全权限）。全局设置，和深度AI 开关
            // 存在同一张 `meta` 表里；完全权限要求深度AI 开着。
            deep::commands::set_permission_mode,
            // 项目：在建项目 + 归档项目。项目属于深度AI，开关关着时列表返回空、
            // 写命令直接拒（见 `deep::commands` 里「项目」那一段）。
            deep::commands::list_projects,
            deep::commands::list_archived_projects,
            deep::commands::list_project_sessions,
            deep::commands::create_project,
            // 「＋ → 项目」建完之后把当前会话挂进去（只改归属，不新建会话）。
            deep::commands::attach_session_to_project,
            deep::commands::rename_project,
            deep::commands::set_project_path,
            deep::commands::archive_project,
            deep::commands::restore_project,
            deep::commands::delete_project,
            deep::commands::create_project_session,
            // 子 Agent（全局定义 + 项目应用）：定义 CRUD、项目侧关联、后台运行查看/停止。
            deep::supervisor::commands::list_subagents,
            deep::supervisor::commands::create_subagent,
            deep::supervisor::commands::update_subagent,
            deep::supervisor::commands::delete_subagent,
            deep::supervisor::commands::duplicate_subagent,
            deep::supervisor::commands::set_subagent_enabled,
            deep::supervisor::commands::set_subagent_projects,
            deep::supervisor::commands::set_project_subagents,
            deep::supervisor::commands::subagent_tool_catalog,
            deep::supervisor::commands::list_subagent_runs,
            deep::supervisor::commands::list_all_subagent_runs,
            deep::supervisor::commands::cancel_subagent_run,
            deep::supervisor::commands::cancel_subagent_runs,
            deep::supervisor::commands::read_subagent_report,
            // 计划：前端用 get_plan / list_plan_summaries 展示；模型通过
            // `kivai_plan` 写回，用户只能结束计划（不能手改步骤）。
            deep::plan::get_plan,
            deep::plan::list_plan_summaries,
            deep::plan::end_plan,
            deep::plan::hide_plan_from_board,
            deep::plan::hide_finished_plans_from_board,
            // 技能：界面用的读写入口。和模型工具分开，不经过工具门禁。
            deep::skill_commands::list_skills,
            deep::skill_commands::read_skill,
            deep::skill_commands::list_skill_history,
            deep::skill_commands::read_skill_history,
            deep::skill_commands::restore_skill_history,
            deep::skill_commands::save_skill,
            deep::skill_commands::create_skill,
            deep::skill_commands::archive_skill,
            deep::skill_commands::list_skill_drafts,
            deep::skill_commands::read_skill_draft,
            deep::skill_commands::save_skill_draft,
            deep::skill_commands::accept_skill_draft,
            deep::skill_commands::discard_skill_draft,
            // 自动化：自动沉淀 + 技能维护（都在「技能」左栏里）。
            deep::skill_commands::get_skill_automation,
            deep::skill_commands::set_skill_review_settings,
            deep::skill_commands::set_skill_index_settings,
            deep::skill_commands::test_skill_review_model,
            deep::skill_commands::set_skill_curator_settings,
            deep::skill_commands::run_skill_curator,
            deep::skill_commands::set_skill_flags,
            deep::skill_commands::set_skill_managed,
            deep::skill_commands::set_skill_enabled,
            deep::skill_commands::reveal_skill_folder,
            deep::skill_commands::reveal_archived_skill_folder,
            deep::skill_commands::inspect_skill_import,
            deep::skill_commands::import_skills,
            deep::skill_commands::list_archived_skills,
            deep::skill_commands::read_archived_skill,
            deep::skill_commands::delete_archived_skill,
            deep::skill_commands::restore_archived_skill,
            // （这里原来注册着三个 MCP 服务器配置命令。现在配置写在数据目录的
            // `mcp.json` 里，界面与命令一起删了——理由写在 `deep::commands`
            // 里那段注释。）
            deep::commands::send_message_deep,
            // 计划卡片上点选项：把选择写进计划、不落用户消息，然后接着跑一轮。
            deep::commands::answer_plan_choice,
            // 用户在确认框上点的那一下。它是**另一条**命令（不是
            // `send_message_deep` 的返回值）：那一轮正挂在 `await` 上等它。
            deep::commands::confirm_tool,
            // 本轮中途收回「全部允许」。只影响还没发生的调用。
            deep::commands::revoke_auto_approve,
            // 产出：全局一张列表，和会话无关。登记在 `kivai_output` 工具里做，
            // 落库在 `send_message_deep` 收尾时做；这里只有读和「打开/显示/移除」。
            deep::commands::list_outputs,
            deep::commands::open_output,
            deep::commands::reveal_output,
            deep::commands::remove_output,
            deep::commands::remove_outputs,
            // 扩展管理器与工具窗口。清单/发现/运行时在 `deep::extension`，
            // 这里只把命令接到前端。
            deep::extension::host::list_extensions,
            deep::extension::host::set_extension_enabled,
            // 本地 MCP 插件第一次启用前的确认；装包前只看不装的预览。
            deep::extension::host::extension_mcp_approve,
            deep::extension::host::inspect_extension_package,
            // 确认策略：哪些确认框可以不再弹。
            deep::extension::policy::extension_policy_status,
            deep::extension::policy::extension_policy_approve,
            deep::extension::policy::extension_policy_revoke,
            deep::extension::policy::extension_policy_pause,
            deep::extension::policy::extension_policy_state,
            deep::extension::policy::extension_policy_audit,
            // 能力授权：扩展能用宿主的哪些能力。
            deep::extension::capability::extension_capability_status,
            deep::extension::capability::extension_capability_approve,
            deep::extension::capability::extension_capability_revoke,
            // 第 3 层：模型 → 扩展动作的可见性开关。
            deep::extension::visibility::extension_action_set_enabled,
            deep::extension::host::add_extension_module,
            deep::extension::host::rename_extension_module,
            deep::extension::host::remove_extension_module,
            deep::extension::host::add_extension_to_module,
            deep::extension::host::move_extension_between_modules,
            deep::extension::host::move_extension_to_root,
            deep::extension::host::reorder_extension_level2,
            deep::extension::host::reorder_extension_module_members,
            deep::extension::host::add_extension_package,
            deep::extension::host::remove_extension_package,
            deep::extension::host::extension_storage_get,
            deep::extension::host::extension_storage_set,
            deep::extension::host::open_extension_window,
            deep::extension::host::open_extension_tool,
            deep::extension::host::open_manual_browser,
            deep::extension::host::list_embedded_processes,
            deep::extension::host::close_embedded_process,
            // 终端：宿主自己画的 PowerShell / cmd。只有主窗口、只有一个内置的
            // 终端进程能调；模型碰不到它们（没有工具、没有动作、没有桥方法）。
            terminal::terminal_open,
            terminal::terminal_list,
            terminal::terminal_write,
            terminal::terminal_resize,
            terminal::terminal_close,
            // 浏览器工具：和终端同一套规矩（只接主 webview、只认内置浏览器进程），
            // 但它操作的是窗口里的子 webview，所以每条命令都是 async
            // （`add_child` 在同步命令里会在 Windows 上死锁）。
            browser::browser_tab_open,
            browser::browser_tab_list,
            browser::browser_tab_close,
            browser::browser_set_active,
            browser::browser_set_visible,
            browser::browser_hide_all,
            browser::browser_set_bounds,
            browser::browser_navigate,
            browser::browser_back,
            browser::browser_forward,
            browser::browser_reload,
            browser::browser_open_external,
            browser::user_manual_url,
            deep::extension::host::embedded_process_set_title,
            deep::extension::host::extension_window_info,
            deep::extension::host::extension_window_close,
            deep::extension::host::extension_window_set_title,
            deep::extension::host::extension_window_minimize,
            deep::extension::host::extension_window_start_drag,
            deep::extension::host::extension_shortcut_forward,
            deep::extension::host::extension_ui_action,
            deep::extension::host::extension_ui_native,
            deep::extension::host::extension_ui_run,
            deep::extension::host::extension_ui_confirm,
            // 界面外观：主窗口读/恢复默认；扩展工具上传背景、应用、恢复。
            // 每个工具命令都按调用窗口解析宿主，只验「调用方是一个工具窗口」。
            deep::extension::appearance::appearance_get,
            deep::extension::appearance::appearance_reset,
            deep::extension::appearance::extension_ui_appearance_get,
            deep::extension::appearance::extension_ui_appearance_upload,
            deep::extension::appearance::extension_ui_appearance_remove_background,
            deep::extension::appearance::extension_ui_appearance_apply,
            deep::extension::appearance::extension_ui_appearance_reset,
            // 「MCP 服务器」工具窗口的后端。每个命令都按调用窗口做鉴权，只有所属
            // 包声明了 `mcp.manage` 能力的工具窗口能用。
            deep::mcp::manage::mcp_config_read,
            deep::mcp::manage::mcp_server_save,
            deep::mcp::manage::mcp_server_delete,
            deep::mcp::manage::mcp_server_set_enabled,
            deep::mcp::manage::mcp_server_test,
            deep::mcp::manage::mcp_allow_remove,
            // MCP 形态：开配置、本地插件行的 env 和测试。
            deep::mcp::manage::mcp_config_open,
            deep::mcp::manage::relay_dir_open,
            deep::mcp::manage::mcp_local_env_save,
            deep::mcp::manage::mcp_plugin_test,
            deep::mcp::manage::mcp_plugin_config_open,
            // MCP 提示词：主窗口只读，不走 `mcp.manage`。命令自己判深度AI，
            // 服务器按各自的开关过滤；提示词只填进输入框，不执行、不自动发送。
            // 先列服务器（不连接），用户点开某台才去读它的提示词。
            deep::mcp::prompt::mcp_prompt_servers,
            deep::mcp::prompt::mcp_prompts_list,
            deep::mcp::prompt::mcp_prompt_get,
            // 标题栏节点树。只记引用；插件在命令里被拒绝。
            deep::extension::host::list_titlebar_nodes,
            deep::extension::host::add_titlebar_node,
            deep::extension::host::rename_titlebar_node,
            deep::extension::host::delete_titlebar_node,
            deep::extension::host::reorder_titlebar_nodes,
            deep::extension::host::restore_default_titlebar,
            // （这里原来注册着 `list_launchable_apps`，给设置面板里那块「能启动的
            // 应用」只读名单用的。2026-10-17 用户要求删掉那一块，命令跟着一起删了
            // ——理由写在 `deep::commands` 里那段注释。）
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // 退出前把终端里的 shell 全部收掉。
            //
            // 为什么必须在 `RunEvent::Exit` 做而不是只写在托盘菜单里：真正退出的
            // 入口不止一个（托盘「退出」、标题栏菜单、`quit_app` 命令），漏掉哪
            // 一个都会留下一串没有窗口、也没有人能再操作的 PowerShell。这里一次
            // 盖住全部。
            if let tauri::RunEvent::Exit = event
                && let Some(state) = app.try_state::<AppState>()
            {
                state.terminals.close_all();
                // 后台命令也是同一档：不留下来路不明的 node.exe / cargo.exe。
                state.commands.close_all();
                // 浏览器子 webview 同一档：它们不是独立窗口，进程走了没人收的话
                // Windows 那边会留下没有宿主的 WebView2 进程。
                state.browsers.close_all();
                // 中转只关监听，**不动库**：Kivai 退出不等于插件禁用，没投递的
                // 结果要留到下次启动继续投。
                let relay = state.relay.clone();
                tauri::async_runtime::block_on(relay.shutdown());
            }
        });
}
