//! `kivai_load`：按需加载工具组。
//!
//! 这是**面向模型**的加载入口。它只在启用按需加载时出现（见
//! `ToolSet::with_meta`）；执行层遇到没装进请求的组内工具也会自动装
//! （见 `agent::run_tool`），所以它更像是「先看参数 / 一次装多组」的优化入口。
//! 加载结果记在会话级的 [`ActivationState`](crate::tools::catalog::ActivationState)
//! 上，同一轮里立刻生效，后续轮次也一直有效，直到上下文压缩或换会话。
//!
//! 它不判断任何权限：组目录里只有这一轮本来就 eligible 的工具。加载只改
//! “请求里带不带 schema”，执行仍然走 `agent::run_tool` 的那道门。

use super::{Tool, ToolCtx};
use crate::tools::ToolFailure;
use async_trait::async_trait;
use serde_json::Value;

/// 一次加载的入口。
pub struct LoadTools;

#[async_trait]
impl Tool for LoadTools {
    fn name(&self) -> &str {
        "kivai_load"
    }

    /// 加载本身不碰外部状态，只是把声明装进请求；不需要确认。
    fn is_local(&self) -> bool {
        false
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn description(&self) -> &str {
        "按组加载工具的完整用法。系统提示词的「工具索引」每行是 \
         `组 id：说明（N 个工具）`；想先看参数或一次装多组，就把组 id 放进 \
         groups（可一次多个）。加载过的组本会话有效，不用重复加载；常驻工具\
         不需要加载。没加载的组直接调用也会自动装上，提前加载只是为了先看参数。"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "groups": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "要加载的组 id，如 [\"ui\"]；按索引逐字抄。"
                }
            },
            "required": ["groups"]
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let Some(catalog) = ctx.catalog else {
            return Err(ToolFailure::failed(
                "这一轮没有启用按需加载，所有工具本来就能直接调用。",
            ));
        };

        let ids: Vec<String> = match args.get("groups") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => return Err(ToolFailure::failed("缺少 groups 参数，要给一个组 id 数组。")),
        };
        if ids.is_empty() {
            return Err(ToolFailure::failed("groups 是空的，没有要加载的组。"));
        }

        let loaded = catalog.activate(&ids).map_err(ToolFailure::failed)?;
        let all = catalog.groups();
        let mut out = String::new();
        for id in &loaded {
            if let Some(group) = all.iter().find(|g| &g.id == id) {
                out.push_str(&format!(
                    "已加载「{}」（{}）：{}。\n",
                    group.label,
                    group.id,
                    group.tools.join("、")
                ));
            } else {
                out.push_str(&format!("已加载 {}。\n", id));
            }
        }
        let active = catalog.active_groups();
        out.push_str(&format!(
            "这个会话现在加载了 {} 组：{}。这些组里的工具现在可以直接调用。",
            active.len(),
            if active.is_empty() {
                "（没有）".to_string()
            } else {
                active.join("、")
            }
        ));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 按需加载工具的 schema 也每轮都付；压短后用预算钉住。
    #[test]
    fn the_schema_stays_within_budget() {
        let spec = LoadTools.spec();
        let desc = spec.description.chars().count();
        assert!(desc <= 140, "说明长到 {desc} 字：{}", spec.description);
        let params = serde_json::to_string(&spec.parameters).unwrap();
        let chars = params.chars().count();
        assert!(chars <= 155, "参数 schema 长到 {chars} 字：{params}");
    }

    /// 加载组、会话内有效、常驻不用加载——这三条不能压没。
    #[test]
    fn the_description_keeps_the_loading_contract() {
        let d = LoadTools.description();
        for word in ["组 id", "groups", "本会话", "常驻"] {
            assert!(d.contains(word), "说明丢了「{word}」：{d}");
        }
    }
}
