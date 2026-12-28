//! `kivai_plan` —— 主模型手里的执行计划。
//!
//! ## 为什么整份写回
//!
//! 见 `crate::plan` 的模块文档：增量命令要求模型记住「当前步骤 id」，弱模型
//! 恰恰最容易在这里错。整份写回 + Rust 侧全量校验，把「状态机」从模型脑子里
//! 挪到代码里。
//!
//! ## 为什么不需要用户确认
//!
//! 它只往 Kivai 自己的库里写一份任务说明，不碰用户磁盘、不跑程序、不扩权。
//! 计划里写着「要改哪个文件」并不等于获得了改那个文件的许可——真正的动作仍然
//! 要过各自的确认框。给这一步加确认，只会训练用户无脑点允许。

use super::{Tool, ToolCtx};
use crate::deep::plan::render_receipt;
use crate::deep::tools::Risk;
use crate::permission::PermissionMode;
use crate::plan::PlanDocument;
use crate::tools::ToolFailure;
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct PlanTool;

#[async_trait]
impl Tool for PlanTool {
    fn name(&self) -> &str {
        "kivai_plan"
    }

    fn group(&self) -> Option<&str> {
        Some("plan")
    }

    fn group_label(&self) -> Option<&str> {
        Some("计划")
    }

    fn is_local(&self) -> bool {
        // 计划是 Kivai 自己的账，不需要工作目录。
        false
    }

    fn required_mode(&self) -> PermissionMode {
        // 不碰用户电脑：仅可查看下也要能拆计划、能标状态。
        PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn description(&self) -> &str {
        // 细协议（blocked 怎么写、选项视角、回答后怎么记 decisions）在系统提示的
        // PLAN_ADDON 里；按需加载时它随 `plan` 组加载后每轮都在。这里只留 schema
        // 自己才说得清、弱模型扫一眼就得知道的事：整份写回、必填字段、单步
        // in_progress、上限、不扩权。
        "管理这次对话的执行计划：复杂、多步骤任务先拆成有序步骤；简单问题不用。\n\
         每次写回**整份计划**（不是增量命令）：目标、需求、步骤、决策、假设。\
         每步必有 `done_when`，最多一步 in_progress；做完或卡住立刻写回。\n\
         最多 20 步、10 条需求。换题或放弃时传 `end=true` 结束旧计划（goal/steps 可留空）。\
         计划**不扩大任何权限**。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "end": {
                    "type": "boolean",
                    "description": "true 时结束计划，忽略 goal/steps。"
                },
                "end_reason": {
                    "type": "string",
                    "description": "结束原因（≤80 字）。"
                },
                "goal": {
                    "type": "string",
                    "description": "要交付什么（≤200 字）。"
                },
                "requirements": {
                    "type": "array",
                    "description": "验收要求（≤10 条、每条 ≤80 字）；别抄步骤。",
                    "items": { "type": "string" }
                },
                "steps": {
                    "type": "array",
                    "description": "有序步骤（最多 20 步）。",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "稳定短 id（字母/数字/_-，≤32），写回沿用。"
                            },
                            "title": {
                                "type": "string",
                                "description": "做什么（≤80 字）。"
                            },
                            "done_when": {
                                "type": "string",
                                "description": "怎么算做完（必填，≤200 字）：写可观察、可判定的结果。"
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "blocked", "done", "skipped"],
                                "description": "步骤状态；最多一步 in_progress。"
                            },
                            "note": {
                                "type": "string",
                                "description": "可选：进展或结果（≤160 字）。"
                            },
                            "covers": {
                                "type": "array",
                                "items": { "type": "integer" },
                                "description": "对应 requirements 的下标（0 起），用于核对需求覆盖。"
                            },
                            "blocked": {
                                "type": "object",
                                "description": "只在 status=blocked 时：问用户什么。",
                                "properties": {
                                    "question": {
                                        "type": "string",
                                        "description": "真正卡住的问题（≤200 字）；相关的并成一条。"
                                    },
                                    "options": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "description": "可选项（≤4 个，每个 ≤80 字）。"
                                    },
                                    "checked": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "description": "问前查过什么（必填，≥1 条、最多 6 条）。"
                                    }
                                },
                                "required": ["question", "checked"]
                            }
                        },
                        "required": ["id", "title", "done_when"]
                    }
                },
                "decisions": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "和用户定下的事（≤12 条、每条 ≤160 字）；定了不再问。"
                },
                "assumptions": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "未确认的假设（≤12 条），写进最终回复让用户纠正。"
                }
            },
            "required": ["goal", "steps"]
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let plan = ctx.plan.ok_or_else(|| {
            ToolFailure::failed("这一轮没有计划通道（应用内部没接上），先把任务直接做掉并告诉用户。")
        })?;
        if args.get("end").and_then(Value::as_bool) == Some(true) {
            let reason = args.get("end_reason").and_then(Value::as_str);
            let receipt = plan.end(reason).map_err(ToolFailure::failed)?;
            return Ok(render_receipt(&receipt));
        }
        let document: PlanDocument = serde_json::from_value(args.clone()).map_err(|e| {
            ToolFailure::failed(format!(
                "计划参数不符合格式：{e}。按工具声明重写一份完整计划再调用。"
            ))
        })?;
        let receipt = plan.save(document).map_err(ToolFailure::failed)?;
        Ok(render_receipt(&receipt))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只要挂了计划工具，这份 schema 就跟着请求走；这次压短了，用预算钉住。
    #[test]
    fn the_schema_stays_within_budget() {
        let spec = PlanTool.spec();
        let desc = spec.description.chars().count();
        assert!(desc <= 205, "说明长到 {desc} 字：{}", spec.description);
        let params = serde_json::to_string(&spec.parameters).unwrap();
        let chars = params.chars().count();
        assert!(chars <= 1545, "参数 schema 长到 {chars} 字：{params}");
    }

    /// 弱模型可能只扫工具说明：这几条核心契约必须在说明本体里看得到。
    /// 更细的 blocked / decisions 协议在系统提示的 `PLAN_ADDON` 里。
    #[test]
    fn the_description_keeps_the_core_contract() {
        let d = PlanTool.description();
        for word in [
            "整份",
            "增量",
            "done_when",
            "in_progress",
            "不扩大任何权限",
            "20 步",
            "10 条需求",
        ] {
            assert!(d.contains(word), "说明漏了「{word}」：{d}");
        }
        let spec = PlanTool.spec();
        assert_eq!(spec.parameters["required"], serde_json::json!(["goal", "steps"]));
        assert_eq!(
            spec.parameters["properties"]["steps"]["items"]["required"],
            serde_json::json!(["id", "title", "done_when"])
        );
    }
}
