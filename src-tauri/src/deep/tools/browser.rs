//! `kivai_browser` —— 完全权限下模型操作浏览器工具。
//!
//! ## 为什么单独一个工具，而不是给 `kivai_read_page` 加参数
//!
//! 读页面和驱动浏览器是两件事：
//!
//! - 读页面有用户明示的要求（`page::user_asked`），是**隐私**边界；
//! - 驱动浏览器是**动作**，只该在完全权限下出现。
//!
//! 合在一起的话，「用户没要求看」和「这一档不许动」会被塞进同一个判据里，
//! 下次改任何一边都会碰到另一边。这里只做动作，读文字仍然回 `kivai_read_page`。
//!
//! ## 口子有多大
//!
//! 只覆盖浏览器工具栏本来就有的操作：地址、前进/后退/刷新、标签页。
//! **没有**点击页面元素、输入文字、执行页面脚本——那些不是「多一个枚举值」，
//! 要单独设计。工具本身也不创建浏览器界面：用户得先把浏览器工具打开。
//!
//! ## 为什么这里不判权限
//!
//! `required_mode()` 声明 `Full`，`ToolSet` 过滤、`agent::run_tool` 复核都用它；
//! `ctx.browser` 也只在完全权限下才是 `Some`。工具内部再判一次「当前是不是完全
//! 权限」只会多出第三个判据。

use super::{Risk, Tool, ToolCtx, arg_str, arg_str_opt};
use crate::deep::policy::ToolFailure;
use crate::permission::PermissionMode;
use crate::tools::confirm::Gate;
use crate::tools::BrowserAction;
use serde_json::{Value, json};

pub struct Browser;

#[async_trait::async_trait]
impl Tool for Browser {
    fn name(&self) -> &str {
        "kivai_browser"
    }

    fn group(&self) -> Option<&str> {
        Some("browser")
    }

    fn group_label(&self) -> Option<&str> {
        Some("浏览器")
    }

    fn description(&self) -> &str {
        "操作用户已打开的 Kivai 浏览器工具：打开网址、前进/后退/刷新、\
         列出/新建/切换/关闭标签页。只有「完全权限」下才出现。\
         ⚠️ 只能驱动**已经打开**的浏览器工具；没打开会失败，\
         请用户先在工具面板里打开浏览器。\
         不能点页面里的链接/按钮、不能填输入框、不能执行脚本；\
         看页面文字用 `kivai_read_page`，且只在用户明确要求时才行。\
         操作会换掉用户正在看的页面：新任务优先用 `new_tab`。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "open", "new_tab", "back", "forward", "reload",
                        "tabs", "switch_tab", "close_tab"
                    ],
                    "description": "要做的动作。"
                },
                "url": {
                    "type": "string",
                    "description": "open 必填；new_tab 可选。http/https 网址，没写协议补 https://。"
                },
                "tab_id": {
                    "type": "string",
                    "description": "switch_tab / close_tab 必填；先调 tabs，从返回里逐字抄。"
                }
            },
            "required": ["action"]
        })
    }

    fn required_mode(&self) -> PermissionMode {
        PermissionMode::Full
    }

    fn risk(&self) -> Risk {
        Risk::Execute
    }

    /// 这是一个 `Execute` 工具，所以元数据上仍然是「默认会问」——注册表用
    /// `needs_confirmation` 核对放行名单，`confirmation()` 也从它派生。
    /// 真正执行时挡在前面的是下面的 `gate`（完全权限那一档本来就跳过所有确认）。
    fn needs_confirmation(&self) -> bool {
        true
    }

    /// 完全权限是唯一能走到这里的档，而那一档**本来就跳过所有确认**
    /// （`FrontendConfirmer::ask` 第一行）。所以这里直接放行，不构造一个永远
    /// 来不及显示的确认框——`Tool::ask` 的默认实现是「拒绝」，不覆写的话这个
    /// 工具会在 `confirm()` 里先撞上它。
    ///
    /// `needs_confirmation()` 显式给 `true`：注册表用它核对「默认会不会问」，
    /// 而这是一个 `Execute` 工具。能力判据仍然只有 `required_mode` 一处。
    fn gate(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
        Ok(Gate::Pass)
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        // 先把动作解析完：参数写错时报的是「动作不存在」，而不是拿一个残缺的
        // 动作去碰浏览器。解析成功之后才需要那条通道。
        let action = match arg_str(args, "action")?.as_str() {
            "open" => BrowserAction::OpenUrl {
                url: arg_str(args, "url")?,
            },
            "new_tab" => BrowserAction::NewTab {
                url: arg_str_opt(args, "url"),
            },
            "back" => BrowserAction::Back,
            "forward" => BrowserAction::Forward,
            "reload" => BrowserAction::Reload,
            "tabs" => BrowserAction::ListTabs,
            "switch_tab" => BrowserAction::SwitchTab {
                tab_id: arg_str(args, "tab_id")?,
            },
            "close_tab" => BrowserAction::CloseTab {
                tab_id: arg_str(args, "tab_id")?,
            },
            other => {
                return Err(ToolFailure::failed(format!(
                    "不认识的浏览器动作「{other}」。能用的是：\
                     open / new_tab / back / forward / reload / tabs / switch_tab / close_tab。"
                )));
            }
        };

        let Some(browser) = ctx.browser else {
            return Err(ToolFailure::denied(
                "只有「完全权限」下才能操作浏览器工具，当前这一档没有这个能力。",
            ));
        };
        browser.control_browser(action).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use crate::tools::BrowserControl;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-browser-tool-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<BrowserAction>>);

    #[async_trait::async_trait]
    impl BrowserControl for Recorder {
        async fn control_browser(&self, action: BrowserAction) -> Result<String, ToolFailure> {
            self.0.lock().unwrap().push(action);
            Ok("ok".into())
        }
    }

    fn ctx_with<'a>(ws: &'a Workspace, rec: &'a Recorder) -> ToolCtx<'a> {
        let mut ctx = ToolCtx::reading(ws, CancellationToken::new());
        ctx.browser = Some(rec);
        ctx
    }

    /// 这一条是「完全权限才出现」的声明面：`ToolSet` 和 `run_tool` 都读它。
    #[test]
    fn it_needs_full_permission() {
        assert_eq!(Browser.required_mode(), PermissionMode::Full);
    }

    /// 它只在完全权限下能跑，而那一档跳过所有确认——所以 `gate` 必须直接放行。
    ///
    /// 不覆写的话，`confirm()` 会先调 `Tool::ask` 的默认实现（拒绝），于是在完全
    /// 权限下也永远执行不到。`needs_confirmation` 仍然是 `true`：注册表按它核对
    /// 「这是个 Execute 工具」。
    #[tokio::test]
    async fn it_passes_the_gate_without_building_a_confirmation() {
        let tmp = TempDir::new();
        let ws = Workspace::new(&tmp.0).unwrap();
        let rec = Recorder::default();
        let ctx = ctx_with(&ws, &rec);
        assert!(Browser.needs_confirmation(), "注册表靠它核对 Execute 工具的放行名单");
        assert_eq!(Browser.gate(&json!({ "action": "tabs" }), &ctx).unwrap(), Gate::Pass);
    }

    /// 没有完全权限的通道时必须拒绝，而且不能悄悄变成「允许一次空操作」。
    #[tokio::test]
    async fn without_the_channel_it_is_denied() {
        let tmp = TempDir::new();
        let ws = Workspace::new(&tmp.0).unwrap();
        let ctx = ToolCtx::reading(&ws, CancellationToken::new());
        let e = Browser
            .run(&json!({ "action": "tabs" }), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("完全权限"), "{}", e.message());
    }

    /// 动作名和参数要一对一对上；错一个词就是一句人话，不是 panic。
    #[tokio::test]
    async fn actions_are_parsed() {
        let tmp = TempDir::new();
        let ws = Workspace::new(&tmp.0).unwrap();
        let rec = Recorder::default();
        let ctx = ctx_with(&ws, &rec);

        for (args, want) in [
            (
                json!({ "action": "open", "url": "https://example.com" }),
                BrowserAction::OpenUrl {
                    url: "https://example.com".to_string(),
                },
            ),
            (
                json!({ "action": "new_tab" }),
                BrowserAction::NewTab { url: None },
            ),
            (
                json!({ "action": "switch_tab", "tab_id": "bt-1" }),
                BrowserAction::SwitchTab {
                    tab_id: "bt-1".to_string(),
                },
            ),
            (json!({ "action": "reload" }), BrowserAction::Reload),
        ] {
            Browser.run(&args, &ctx).await.unwrap();
            let got = rec.0.lock().unwrap().pop().unwrap();
            assert_eq!(got, want);
        }

        let e = Browser
            .run(&json!({ "action": "click" }), &ctx)
            .await
            .unwrap_err();
        assert!(e.message().contains("click"), "{}", e.message());
    }

    /// 缺 `url` / `tab_id` 要在碰浏览器之前被拦下。
    #[tokio::test]
    async fn missing_arguments_are_readable_errors() {
        let tmp = TempDir::new();
        let ws = Workspace::new(&tmp.0).unwrap();
        let rec = Recorder::default();
        let ctx = ctx_with(&ws, &rec);

        for args in [
            json!({ "action": "open" }),
            json!({ "action": "switch_tab" }),
            json!({ "action": "close_tab" }),
        ] {
            let e = Browser.run(&args, &ctx).await.unwrap_err();
            assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        }
        assert!(rec.0.lock().unwrap().is_empty(), "不该执行任何动作");
    }
}
