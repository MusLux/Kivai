//! `kivai_ui_wait` —— 等一个窗口（或窗口里的某个控件）出现。只读，不问。
//!
//! 典型用法：`kivai_launch_app` 之后等窗口起来；点了一个按钮之后等下一个界面
//! 出现。它每 200 毫秒重新看一次，**不缓存**任何上一次的结果——界面是活的，
//! 缓存等于拿旧地图找新路。
//!
//! 匹配规则和另外三个工具完全一样：窗口标题/控件字段逐字一致（大小写不敏感）。
//! 出现多个匹配时**立刻失败**并列候选，不会随便挑一个等。

use super::super::{Risk, Tool, ToolCtx, ToolLimits};
use super::super::super::policy::ToolFailure;
use super::{
    ControlQuery, Lookup, WindowQuery, describe_found, limits, lookup_control, lookup_window,
    many_controls_text, many_windows_text, parse_control_arg, parse_window_query, timeout_of,
    with_ui,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub struct Wait;

/// 两次检查之间隔多久。200ms 足够让界面动起来，又不会把 CPU 吃满。
const POLL: Duration = Duration::from_millis(200);

#[async_trait::async_trait]
impl Tool for Wait {
    fn name(&self) -> &'static str {
        "kivai_ui_wait"
    }

    fn group(&self) -> Option<&str> {
        Some("ui")
    }

    fn group_label(&self) -> Option<&str> {
        Some("窗口与控件")
    }

    fn description(&self) -> &'static str {
        "等一个窗口（或窗口里的某个控件）出现，每 200ms 查一次。\
         kivai_launch_app 之后等窗口、点完按钮等下一个界面用它。\
         标题和控件字段逐字匹配（大小写不敏感）；多个匹配立刻失败并列候选，\
         不随便挑一个。默认等 8 秒，上限 30 秒。只读，不需要确认。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window": {
                    "type": "string",
                    "description": "窗口标题，逐字一致（大小写不敏感）。"
                },
                "pid": {
                    "type": "integer",
                    "description": "可选；同名窗口有多个时指定进程号。"
                },
                "control": {
                    "type": "object",
                    "description": "可选；还要等这个控件出现。至少给 name、\
                                    automation_id、path 之一；字段同 kivai_ui_act。",
                    "properties": {
                        "name": { "type": "string" },
                        "control_type": { "type": "string" },
                        "automation_id": { "type": "string" },
                        "class_name": { "type": "string" },
                        "path": {
                            "type": "array",
                            "items": { "type": "integer" }
                        }
                    }
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "毫秒；默认 8000，上限 30000。"
                }
            },
            "required": ["window"]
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
            timeout: Some(limits::WAIT_DEFAULT),
            max_timeout: Some(limits::WAIT_MAX),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let window = parse_window_query(args)?;
        let control = parse_control_arg(args)?;
        let wait = timeout_of(args, limits::WAIT_DEFAULT, limits::WAIT_MAX);

        // 外面那层只比轮询多给一秒：正常情况由下面那个循环自己按 wait 收工；
        // 这一秒是留给「最后一次 UIA 调用自己卡住」的。
        let outer = wait + Duration::from_secs(1);
        with_ui(outer, ctx.cancel.clone(), move |auto, cancel| {
            let started = Instant::now();
            loop {
                if cancel.is_cancelled() {
                    return Err(ToolFailure::failed(super::INTERRUPTED));
                }

                let found = match lookup_window(auto, &window)? {
                    Lookup::None => None,
                    Lookup::Many(shown) => {
                        return Err(ToolFailure::failed(many_windows_text(&window, &shown)));
                    }
                    Lookup::One((element, info)) => match &control {
                        None => Some((info, None)),
                        Some(query) => match lookup_control(auto, &element, query, cancel)? {
                            Lookup::None => None,
                            Lookup::Many(shown) => {
                                return Err(ToolFailure::failed(many_controls_text(
                                    query, &shown,
                                )));
                            }
                            Lookup::One((_, found)) => Some((info, Some(found))),
                        },
                    },
                };

                if let Some((found_window, found_control)) = found {
                    let waited = started.elapsed().as_millis();
                    let mut text = format!("等到了（等了 {waited} 毫秒）：\n");
                    text.push_str(&describe_found(&found_window, found_control.as_ref()));
                    text.push_str(
                        "\n现在可以把这个窗口/控件交给 kivai_ui_act（窗口标题逐字抄，\
                         控件用 name / automation_id / path）。",
                    );
                    return Ok(text);
                }

                if started.elapsed() >= wait {
                    return Err(ToolFailure::failed(timeout_text(
                        &window,
                        control.as_ref(),
                        wait,
                    )));
                }
                std::thread::sleep(POLL);
            }
        })
        .await
    }
}

fn timeout_text(window: &WindowQuery, control: Option<&ControlQuery>, wait: Duration) -> String {
    let mut text = format!("等了 {} 毫秒，{}还没出现。", wait.as_millis(), match control {
        Some(_) => "要等的目标",
        None => "窗口",
    });
    text.push_str(&format!("\n窗口条件：{}", window.label()));
    if let Some(control) = control {
        text.push_str(&format!("\n控件条件：{}", control.label()));
    }
    text.push_str(
        "\n先分别列一下现在有什么：kivai_ui_windows 看窗口，kivai_ui_controls 看控件。\
         标题必须逐字一致；应用可能启动得慢，也可能根本没起来。",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_read_only_and_never_asks() {
        let tool = Wait;
        assert_eq!(tool.risk(), Risk::Read);
        assert!(!tool.needs_confirmation());
        assert_eq!(tool.name(), "kivai_ui_wait");
    }

    #[test]
    fn the_timeout_message_names_both_tools() {
        let window = parse_window_query(&json!({ "window": "记事本" })).unwrap();
        let text = timeout_text(&window, None, Duration::from_secs(8));
        assert!(text.contains("kivai_ui_windows"), "{text}");
        assert!(text.contains("kivai_ui_controls"), "{text}");
        assert!(text.contains("8000"), "{text}");
    }

    #[test]
    fn a_control_target_must_be_identifiable() {
        let e = parse_control_arg(&json!({
            "window": "记事本",
            "control": { "control_type": "Edit" }
        }))
        .expect_err("只给类型不算定位");
        assert!(e.message().contains("至少要有"), "{}", e.message());
    }
}
