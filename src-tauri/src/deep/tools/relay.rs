//! 外部任务中转的三个原生工具：派活 / 查状态和结果 / 回应（回答或取消）。
//!
//! ## 和 `spawn_subagent` 的区别
//!
//! 子 Agent 是**在 Kivai 里面**跑的一份定义：它用 Kivai 的工具、确认、工作目录，
//! 所以 Kivai 要管它的权限。中转里的 Worker 是**另一个 Agent 应用**，它有自己的
//! 权限模型、自己的工作目录；Kivai 只把任务说明递过去、按 ETA 问一句、把结果收回
//! 来，不管对方怎么做。
//!
//! 因此派活这一步用 [`PermissionMode::Default`] 而不是 `ReadOnly`：对方会真的
//! 在这台机器上干活（可能写文件、跑命令），仅可查看档不该开这个口子。
//!
//! ## ETA 是承诺，不是装饰
//!
//! `kivai_relay_dispatch` 必填 `eta_minutes`。中转按它算租约、到点写一条催问
//! 事件；Worker 下一次 `relay_work_next` 会看到 `checkIn`。模型自己不定时，
//! 这里也没有「过一会儿再查」的后台循环——**到点是中转催对方，不是 Kivai 轮询**。
//!
//! ## 为什么合成三个
//!
//! 原来的 `status` + `result` 是同一件事的摘要和正文，`cancel` + `answer` 都是
//! 「对一条任务回一句话」。每多一个工具就多一份常驻声明和一次选错的概率；
//! 合并后 `status(task_id)` 直接给全文，`respond(action=…)` 明确选动作，
//! 都不靠模型猜该用哪个工具。

use super::{Risk, Tool, ToolCtx};
use crate::permission::PermissionMode;
use crate::relay::db::{Task, STATUS_CANCELED, STATUS_COMPLETED, STATUS_FAILED};
use crate::relay::DispatchRequest;
use crate::tools::ToolFailure;
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct RelayDispatch;
pub struct RelayStatus;
pub struct RelayRespond;

#[async_trait]
impl Tool for RelayDispatch {
    fn name(&self) -> &str {
        "kivai_relay_dispatch"
    }

    fn group(&self) -> Option<&str> {
        Some("relay")
    }

    fn group_label(&self) -> Option<&str> {
        Some("外部任务")
    }

    fn is_local(&self) -> bool {
        // 中转是宿主服务，不需要工作目录。
        false
    }

    fn required_mode(&self) -> PermissionMode {
        // 对端会在本机真的干活（写文件、跑程序），仅可查看档不放行。
        PermissionMode::Default
    }

    fn risk(&self) -> Risk {
        // 它自己不落盘，但拉起来的对端可能跑命令、写文件。
        Risk::Execute
    }

    fn description(&self) -> &str {
        // 什么时候用、派完怎么等，系统提示的 RELAY_ADDON 里加载 relay 组后每轮都在；
        // 这里只写调用本身必须知道的事。
        "把一条任务派给本机另一个 Agent 应用（如 WorkBuddy）；一句话能答完、\
         或必须用 Kivai 自己的文件/命令行工具的活不要派。\
         对端看不到本次对话，`instructions` 要写全背景、输入、验收和交回格式；\
         `eta_minutes` 给保守估计，到点会催一次。派完继续做自己的事，不要空等或轮询。\
         这是**对等协作**：Kivai 不管控对端的权限，也不替它授权。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "短标题（≤80 字），显示在任务看板上。"
                },
                "instructions": {
                    "type": "string",
                    "description": "完整任务说明：做什么、背景、输出去哪、怎么算做完；\
                                   对端看不到对话历史。"
                },
                "peer": {
                    "type": "string",
                    "description": "指定哪个应用接（如 workbuddy）；不填就谁先来谁接。"
                },
                "eta_minutes": {
                    "type": "integer",
                    "description": "预计完成时间（分钟，1～1440）；到点中转会催一次。"
                },
                "priority": {
                    "type": "integer",
                    "description": "优先级，越大越先被领；默认 0。"
                },
                "payload": {
                    "type": "object",
                    "description": "可选结构化补充（原文、素材路径、参数），原样转交。"
                },
                "max_attempts": {
                    "type": "integer",
                    "description": "掉线后最多重派几次，1–10，默认 3。"
                }
            },
            "required": ["title", "instructions", "eta_minutes"]
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let relay = ctx.relay.ok_or_else(|| {
            ToolFailure::failed(
                "外部任务中转没有开着。告诉用户去「扩展 → 开元插件 → MCP → 本机 Agent 中转」\
                 打开它，或者这次自己把活做掉。",
            )
        })?;
        let title = args
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let instructions = args
            .get("instructions")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let peer = args
            .get("peer")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let eta_minutes = args.get("eta_minutes").and_then(|v| v.as_i64());
        let priority = args.get("priority").and_then(|v| v.as_i64()).unwrap_or(0);
        let max_attempts = args.get("max_attempts").and_then(|v| v.as_i64());
        let payload = args.get("payload").cloned().filter(|v| !v.is_null());

        let task = relay
            .dispatch(DispatchRequest {
                title,
                instructions,
                peer,
                eta_minutes,
                priority,
                payload,
                max_attempts,
            })
            .map_err(ToolFailure::failed)?;

        Ok(format!(
            "已派给外部任务中转：{}（id {}）。\n预计 {} 分钟完成，到点中转会去问进度。\n\
             对端来领、做完之后结果会自动回到这个会话——现在先继续做别的事，不要空等。",
            task.title,
            task.id,
            eta_minutes.unwrap_or(10)
        ))
    }
}

#[async_trait]
impl Tool for RelayStatus {
    fn name(&self) -> &str {
        "kivai_relay_status"
    }

    fn group(&self) -> Option<&str> {
        Some("relay")
    }

    fn group_label(&self) -> Option<&str> {
        Some("外部任务")
    }

    fn is_local(&self) -> bool {
        false
    }

    fn required_mode(&self) -> PermissionMode {
        PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn description(&self) -> &str {
        "查看本会话派出去的外部任务。不给 `task_id` 就列出全部；给了就读这一条的详情\
         ——进度、对端的问题，以及已完成任务的完整结果和产物（保留 7 天）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "可选。给 id 读这条的详情和完整结果；不给就列本会话全部任务。"
                }
            }
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let relay = ctx.relay.ok_or_else(|| ToolFailure::failed("外部任务中转没有开着。"))?;
        let task_id = args
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tasks = relay.status(task_id).map_err(ToolFailure::failed)?;
        if tasks.is_empty() {
            return Ok("本会话还没有派过外部任务。".to_string());
        }
        let now = crate::db::now_ms();
        let mut out = String::new();
        for task in tasks {
            out.push_str(&format_task(&task, now));
            // 指定 id = 读这一条的详情：完整结果、问题、错误和产物都带上。
            // 列表视图只给摘要，免得把一堆任务的长结果都倒进上下文。
            if task_id.is_some() {
                append_full_detail(&mut out, &task);
                let artifacts = relay.artifacts(&task.id).map_err(ToolFailure::failed)?;
                if !artifacts.is_empty() {
                    out.push_str("\n\n");
                    out.push_str(&crate::relay::artifacts_text(&artifacts));
                }
            }
            out.push('\n');
        }
        Ok(out.trim_end().to_string())
    }
}

#[async_trait]
impl Tool for RelayRespond {
    fn name(&self) -> &str {
        "kivai_relay_respond"
    }

    fn group(&self) -> Option<&str> {
        Some("relay")
    }

    fn group_label(&self) -> Option<&str> {
        Some("外部任务")
    }

    fn is_local(&self) -> bool {
        false
    }

    fn required_mode(&self) -> PermissionMode {
        // 回答和取消都会推进/改变对端的活：仅可查看档不放行，和派活一致。
        PermissionMode::Default
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn description(&self) -> &str {
        "回应一条外部任务：`action=answer` 回答对端的提问（任务状态 input_required 时），\
         `action=cancel` 取消一条还没结束的任务。只有用户能决定的问题先问用户，\
         不要替用户拍板。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "任务 id（`kivai_relay_status` 里能看到）。"
                },
                "action": {
                    "type": "string",
                    "enum": ["answer", "cancel"],
                    "description": "answer = 回答对端的提问；cancel = 取消这条任务。"
                },
                "answer": {
                    "type": "string",
                    "description": "action=answer 时必填：给对端的回答，写清决定和理由。"
                },
                "reason": {
                    "type": "string",
                    "description": "action=cancel 时可选：为什么取消，会记进任务事件。"
                }
            },
            "required": ["task_id", "action"]
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let relay = ctx.relay.ok_or_else(|| ToolFailure::failed("外部任务中转没有开着。"))?;
        let id = args
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolFailure::failed("缺少 task_id。"))?;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        match action {
            "answer" => {
                let answer = args
                    .get("answer")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolFailure::failed("action=answer 时要给 answer 参数。")
                    })?;
                let task = relay.answer(id, answer).map_err(ToolFailure::failed)?;
                Ok(format!(
                    "已把回答交给「{}」，任务回到进行中。",
                    task.title
                ))
            }
            "cancel" => {
                let reason = args.get("reason").and_then(|v| v.as_str());
                let task = relay.cancel(id, reason).map_err(ToolFailure::failed)?;
                Ok(format!("已取消「{}」（{}）。", task.title, task.id))
            }
            "" => Err(ToolFailure::failed(
                "缺少 action：answer 回答提问，cancel 取消任务。",
            )),
            other => Err(ToolFailure::failed(format!(
                "不认识的 action「{other}」：只能是 answer 或 cancel。"
            ))),
        }
    }
}

/// 指定 `task_id` 查看时附带的完整正文。列表视图不调用它：长结果只该在
/// 模型明确要看这一条时进上下文。
fn append_full_detail(out: &mut String, task: &Task) {
    if let Some(result) = &task.result {
        out.push_str("\n\n结果全文：\n");
        out.push_str(result.trim());
    }
    if let Some(question) = &task.question {
        out.push_str("\n\n对端的问题：\n");
        out.push_str(question.trim());
    }
    if let Some(err) = &task.error {
        out.push_str("\n\n错误：\n");
        out.push_str(err.trim());
    }
}

fn format_task(task: &Task, now: i64) -> String {
    let mut line = format!(
        "- {}｜{}｜{}",
        task.short_id(),
        task.title,
        status_cn(&task.status)
    );
    if let Some(peer) = &task.peer {
        line.push_str(&format!("｜对端 {peer}"));
    }
    if let Some(eta) = task.eta_at {
        if task.status == "working" || task.status == "queued" {
            let left = (eta - now) / 60_000;
            if left >= 0 {
                line.push_str(&format!("｜预计还有 {left} 分钟"));
            } else {
                line.push_str(&format!("｜已超预计 {} 分钟", -left));
            }
        }
    }
    if let Some(progress) = &task.progress {
        line.push_str(&format!("\n  进度：{}", clip(progress, 120)));
    }
    if let Some(question) = &task.question {
        line.push_str(&format!("\n  在等你回答：{}", clip(question, 200)));
    }
    if task.is_finished() {
        if let Some(result) = &task.result {
            line.push_str(&format!("\n  结果：{}", clip(result, 200)));
        }
        if let Some(err) = &task.error {
            line.push_str(&format!("\n  错误：{}", clip(err, 200)));
        }
    }
    line.push_str(&format!("\n  id: {}", task.id));
    line
}

fn clip(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn status_cn(status: &str) -> &'static str {
    match status {
        "queued" => "排队中",
        "working" => "进行中",
        "input_required" => "等待回答",
        STATUS_COMPLETED => "已完成",
        STATUS_FAILED => "失败",
        STATUS_CANCELED => "已取消",
        _ => "未知",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// relay 组加载后这份声明每轮都付；五个合成三个、说明压短了，用预算钉住。
    #[test]
    fn the_schemas_stay_within_budget() {
        for (name, spec, desc_max, params_max) in [
            ("kivai_relay_dispatch", RelayDispatch.spec(), 195, 595),
            ("kivai_relay_status", RelayStatus.spec(), 85, 118),
            ("kivai_relay_respond", RelayRespond.spec(), 115, 410),
        ] {
            let desc = spec.description.chars().count();
            assert!(
                desc <= desc_max,
                "{name} 说明长到 {desc} 字：{}",
                spec.description
            );
            let params = serde_json::to_string(&spec.parameters).unwrap();
            let chars = params.chars().count();
            assert!(
                chars <= params_max,
                "{name} 参数 schema 长到 {chars} 字：{params}"
            );
        }
    }

    /// 合并后的两个新分支要写在 schema 里，不能只靠系统提示：
    /// status 带 id 读全文；respond 用 action 明说自己要回答还是要取消。
    #[test]
    fn the_merged_tools_spell_out_their_branches() {
        let status = RelayStatus.spec();
        assert!(
            status.description.contains("task_id") && status.description.contains("完整结果"),
            "status 的说明没说清给 id 是读全文：{}",
            status.description
        );
        assert!(
            status.parameters.get("required").is_none(),
            "status 的 task_id 必须可选：{}",
            status.parameters
        );

        let respond = RelayRespond.spec();
        assert_eq!(
            respond.parameters["properties"]["action"]["enum"],
            json!(["answer", "cancel"])
        );
        assert_eq!(
            respond.parameters["required"],
            json!(["task_id", "action"])
        );
        assert!(
            respond.description.contains("action=answer")
                && respond.description.contains("action=cancel"),
            "respond 的说明没写清两个 action：{}",
            respond.description
        );
        assert_eq!(
            RelayDispatch.spec().parameters["required"],
            json!(["title", "instructions", "eta_minutes"])
        );
    }
}
