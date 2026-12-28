//! `kivai_ui_controls` —— 列出一个窗口里的控件树。只读，不问。
//!
//! 输出里每一行都带 `path=[...]`，模型可以直接把它交给 `kivai_ui_act`。路径是
//! **当前这一瞬间**的：界面一变（切换标签、弹出菜单、列表滚动加载）编号就可能变，
//! 所以推荐先看 `automation_id` / 精确名字，路径只作兜底。
//!
//! 过滤只决定「哪一行摆出来」，**不改变路径编号**——遍历始终按未过滤的全部子控件
//! 编号。否则按名字过滤一次，输出的路径就全错位了，而模型会拿着错位的路径去点。

use super::super::{Risk, Tool, ToolCtx, ToolLimits};
use super::super::super::policy::ToolFailure;
use super::{
    collect_tree, depth_of, find_window, limits, parse_control_filter, parse_window_query,
    render_controls, timeout_of, with_ui,
};
use serde_json::{Value, json};

pub struct Controls;

#[async_trait::async_trait]
impl Tool for Controls {
    fn name(&self) -> &'static str {
        "kivai_ui_controls"
    }

    fn group(&self) -> Option<&str> {
        Some("ui")
    }

    fn group_label(&self) -> Option<&str> {
        Some("窗口与控件")
    }

    fn description(&self) -> &'static str {
        "列出一个运行中窗口的控件树。每行带 `path=[...]`，可直接交给\
         kivai_ui_act。先看清名字/类型/AutomationId 再操作，不要猜。\
         窗口标题逐字匹配（大小写不敏感），可用 pid 区分同名窗口。只读，不需要确认。\
         只列 UI Automation 暴露的控件：自绘界面、部分游戏/远程桌面可能几乎没有控件。\
         默认 3 层、最多 6 层，一次最多 250 个节点；路径只对当前瞬间有效，界面变了重新列。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window": {
                    "type": "string",
                    "description": "窗口标题，逐字一致（大小写不敏感）；先用 \
                                    kivai_ui_windows 拿到。"
                },
                "pid": {
                    "type": "integer",
                    "description": "可选；同名窗口有多个时指定进程号。"
                },
                "depth": {
                    "type": "integer",
                    "description": "往下列几层；默认 3，最大 6。窗口本身是第 0 层。"
                },
                "name": {
                    "type": "string",
                    "description": "可选；控件名逐字等于它（大小写不敏感，不做包含匹配）。\
                                   过滤不改 path 编号。"
                },
                "control_type": {
                    "type": "string",
                    "description": "可选；只列这种类型（Button、Edit、MenuItem 等），\
                                   大小写不敏感。"
                },
                "automation_id": {
                    "type": "string",
                    "description": "可选；AutomationId 逐字等于它。定位控件最稳的字段。"
                },
                "class_name": {
                    "type": "string",
                    "description": "可选；类名逐字等于它。"
                },
                "path": {
                    "type": "array",
                    "items": { "type": "integer" },
                    "description": "可选；只列这条路径上的控件（从窗口根开始的子控件下标）。"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "毫秒；默认 15000，上限 30000。"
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
            timeout: Some(limits::LIST_TIMEOUT),
            max_timeout: Some(limits::TIMEOUT_MAX),
            ..ToolLimits::default()
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let window = parse_window_query(args)?;
        let filter = parse_control_filter(args)?;
        let depth = depth_of(args);
        let timeout = timeout_of(args, limits::LIST_TIMEOUT, limits::TIMEOUT_MAX);

        with_ui(timeout, ctx.cancel.clone(), move |auto, cancel| {
            let (element, info) = find_window(auto, &window)?;
            if cancel.is_cancelled() {
                return Err(ToolFailure::failed(super::INTERRUPTED));
            }
            let listing = collect_tree(auto, &element, depth, &filter, cancel)?;
            Ok(render_controls(
                &info,
                &listing.nodes,
                depth,
                listing.truncated,
                listing.visit_limited,
                &filter,
            ))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_read_only_and_never_asks() {
        let tool = Controls;
        assert_eq!(tool.risk(), Risk::Read);
        assert!(!tool.needs_confirmation());
        assert_eq!(tool.name(), "kivai_ui_controls");
        assert_eq!(tool.spec().parameters["required"][0], "window");
    }

    #[test]
    fn the_schema_lists_the_fields_the_parser_understands() {
        let params = Controls.parameters();
        let props = params["properties"]
            .as_object()
            .expect("properties 是对象");
        for key in [
            "window",
            "pid",
            "depth",
            "name",
            "control_type",
            "automation_id",
            "class_name",
            "path",
            "timeout_ms",
        ] {
            assert!(props.contains_key(key), "schema 少了 {key}");
        }
    }
}
