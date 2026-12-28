//! `kivai_ui_windows` —— 列出**当前**有哪些顶层窗口。只读，不问。
//!
//! 这是所有 UI 操作的入口：模型先看一眼真实存在的标题，再决定后面点哪儿。
//! 窗口标题会随着文档名、未读消息、网页标题变，所以**每次操作前都要重新列**，
//! 不要把上一轮的标题记在心里。
//!
//! 只读是指「不点击、不聚焦、不改内容」：这里调用的都是 UIA 的属性读取。
//! 它读不到窗口里的正文，也读不到密码框里的内容——只列窗口这一层。

use super::super::{Risk, Tool, ToolCtx, ToolLimits};
use super::super::super::policy::ToolFailure;
use super::{limits, list_windows, render_windows, timeout_of, with_ui};
use serde_json::{Value, json};

pub struct Windows;

#[async_trait::async_trait]
impl Tool for Windows {
    fn name(&self) -> &'static str {
        "kivai_ui_windows"
    }

    fn group(&self) -> Option<&str> {
        Some("ui")
    }

    fn group_label(&self) -> Option<&str> {
        Some("窗口与控件")
    }

    fn description(&self) -> &'static str {
        "列出**当前**所有顶层窗口（标题、PID、HWND、类名、类型、位置）。操作 \
         Windows 应用的第一步：先拿逐字标题，再交给 kivai_ui_controls / \
         kivai_ui_act。标题会随文档名、未读消息变化，每次动手前重新列，别凭记忆写。\
         `name` 可选，必须逐字一致（大小写不敏感）。\
         只读，不点击、不聚焦、不需要确认。列不出正文，也读不到密码框；\
         最多 80 个窗口，截断会写明。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "可选；只列标题逐字等于它的窗口（大小写不敏感）。\
                                   默认全部。"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "毫秒；默认 15000，上限 30000。"
                }
            }
        })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            timeout: Some(limits::LIST_TIMEOUT),
            max_timeout: Some(limits::TIMEOUT_MAX),
            ..ToolLimits::default()
        }
    }

    // needs_confirmation 用默认的 false：只读。

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let filter = match args.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => {
                return Err(ToolFailure::failed(
                    "参数 name 是空的。要列全部窗口就别给 name。",
                ));
            }
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => {
                return Err(ToolFailure::failed(format!(
                    "参数 name 该是一个字符串，收到的是 {other}。"
                )));
            }
        };
        let timeout = timeout_of(args, limits::LIST_TIMEOUT, limits::TIMEOUT_MAX);

        with_ui(timeout, ctx.cancel.clone(), move |auto, cancel| {
            if cancel.is_cancelled() {
                return Err(ToolFailure::failed(super::INTERRUPTED));
            }
            let all = list_windows(auto)?;
            let matched: Vec<_> = match &filter {
                Some(name) => all
                    .into_iter()
                    .filter(|(_, info)| super::eq_name(name, &info.title))
                    .map(|(_, info)| info)
                    .collect(),
                None => all.into_iter().map(|(_, info)| info).collect(),
            };

            if matched.is_empty() {
                return Ok(match &filter {
                    Some(name) => format!(
                        "没有标题逐字等于「{name}」的顶层窗口。标题必须逐字一致\
                         （大小写不敏感，空格也算）。去掉 name 列一次全部窗口，\
                         照着 title 抄。"
                    ),
                    None => "当前没有可列出的顶层窗口。可能桌面锁了，或者窗口都是\
                             无标题/零尺寸的那种。"
                        .to_string(),
                });
            }

            let total = matched.len();
            let shown = total.min(limits::WINDOWS);
            let mut text = render_windows(&matched[..shown]);
            if total > shown {
                text.push_str(&format!(
                    "\n还有至少 {} 个窗口没列出来（上限 {}）。加 name 过滤，\
                     或者先关掉一些窗口再列。\n",
                    total - shown,
                    limits::WINDOWS
                ));
            }
            Ok(text)
        })
        .await
    }
}

/// 确认框用不到这个工具，但模块测试要检查「只读三件不确认」。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use crate::deep::tools::ui::parse_window_query;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn it_is_read_only_and_never_asks() {
        let tool = Windows;
        assert_eq!(tool.risk(), Risk::Read);
        assert!(!tool.needs_confirmation());
        let spec = tool.spec();
        assert_eq!(spec.name, "kivai_ui_windows");
        assert_eq!(spec.parameters["type"], "object");
    }

    #[tokio::test]
    async fn an_empty_filter_is_refused_before_touching_the_desktop() {
        let dir = std::env::temp_dir().join(format!(
            "kivai-ui-windows-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ws = Workspace::new(&dir).unwrap();
        let ctx = ToolCtx::reading(&ws, CancellationToken::new());
        let e = Windows
            .run(&json!({ "name": "   " }), &ctx)
            .await
            .expect_err("空过滤不是「列全部」");
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 参数解析是纯的，不碰 UIA——所以这条能离线跑。
    #[test]
    fn a_window_name_is_not_trimmed_out_of_existence() {
        let q = parse_window_query(&json!({ "window": " 标题 " })).unwrap();
        assert_eq!(q.title, " 标题 ");
    }
}
