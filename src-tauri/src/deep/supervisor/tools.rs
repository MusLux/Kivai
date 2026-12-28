//! 主模型手里的两件编排工具：`list_subagents` 和 `spawn_subagent`。
//!
//! 主对话里的深度AI 模型就是 Supervisor；它不认识「多 Agent 调度器」这种概念，
//! 只认识两件普通工具。这样它判断「要不要派活」用的仍然是它本来就会的那套
//! 「我手里有什么工具、这个任务值不值得用一个」。
//!
//! ## 为什么要有一张名单
//!
//! 子 Agent **看不到主对话**。所以任务必须由主模型写成一份自包含的说明；而
//! 「有哪些子 Agent、各自擅长什么」只能由主模型在看到名单之后决定。名单和工具
//! 来自同一份定义快照（[`supervisor::defs::list`]），不会出现「提示词说有、
//! 调的时候却找不到」。
//!
//! ## 为什么派活不用确认
//!
//! 定义本身是用户亲手配的：能碰哪些工具、权限天花板、用哪个模型，全在配置里。
//! 子 Agent 跑起来之后**没有第二个人能点头**：确认器只在生效档位是完全权限时
//! 直接放行，其余档位任何需要确认的动作都会直接失败，由子模型自己绕路。在这个
//! 前提下，再弹一次「允许它跑吗」只是把已经表达过的授权再问一遍——用户很快
//! 就会学会无脑点允许，而那正是所有确认框失效的样子。

use crate::deep::supervisor::run::{
    ChildOutcome, ChildRequest, ParentAvailability, SubagentRuntime, clip_summary,
};
use crate::deep::tools::Tool;
use crate::domain::{NoticeMeta, Subagent};
use crate::permission::PermissionMode;
use crate::subagent_reports::{PREVIEW_CHARS, REPORT_THRESHOLD_CHARS, preview};
use crate::tools::{Risk, ToolCtx, ToolFailure};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use tauri::Manager;
use tokio_util::sync::CancellationToken;

/// 名单：这个项目里**启用了的**子 Agent。
pub struct ListSubagents {
    defs: Arc<Vec<Subagent>>,
}

impl ListSubagents {
    pub fn new(defs: Vec<Subagent>) -> Self {
        Self {
            defs: Arc::new(defs),
        }
    }
}

#[async_trait]
impl Tool for ListSubagents {
    fn name(&self) -> &str {
        "list_subagents"
    }

    /// 不读工作目录：名单是建这一轮时从库里读好的。工作目录是不是可用由
    /// 门禁决定（没有 `Ready` 时这个工具根本不会挂上）。
    fn is_local(&self) -> bool {
        false
    }

    fn required_mode(&self) -> PermissionMode {
        // 只是读一张已经配好的名单，不启动任何东西。
        PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn description(&self) -> &str {
        "列出这个项目里可用的子 Agent（名字、用途、能用的工具、模型）。\
         只在你需要把一件独立的事交给子 Agent 时先看一眼；普通的问答不需要调用它。"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn run(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        Ok(roster(&self.defs))
    }
}

/// 派活：跑一次子 Agent，把摘要交回主对话。
pub struct SpawnSubagent {
    rt: SubagentRuntime,
    defs: Arc<Vec<Subagent>>,
    parent_session_id: String,
    parent_endpoint: String,
    parent_model: String,
    parent_mode: PermissionMode,
    availability: ParentAvailability,
    /// 后台运行收尾时要发事件、要调续聊。前台的同步路径用不到它。
    app: tauri::AppHandle,
    /// 派活那一轮的联网开关。后台收尾时续聊沿用同一个结论（后台没有界面可读）。
    web_enabled: bool,
}

impl SpawnSubagent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rt: SubagentRuntime,
        defs: Vec<Subagent>,
        parent_session_id: String,
        parent_endpoint: String,
        parent_model: String,
        parent_mode: PermissionMode,
        availability: ParentAvailability,
        app: tauri::AppHandle,
        web_enabled: bool,
    ) -> Self {
        Self {
            rt,
            defs: Arc::new(defs),
            parent_session_id,
            parent_endpoint,
            parent_model,
            parent_mode,
            availability,
            app,
            web_enabled,
        }
    }

    /// 起一条后台运行。返回之后主轮继续跑自己的，这一条自己收尾。
    ///
    /// `task` 是给父会话回执/报告卡片显示的原话；`child_task` 是真正交给子
    /// Agent 的版本（带计划步骤时多了那一段上下文）。两者分开，卡片不会变成
    /// 一段步骤背景。
    ///
    /// 取消令牌**是新建的**，不是父轮的子令牌：主对话这一轮马上就会结束，
    /// 用户下一条消息会换掉 `begin_generation` 的槽位；后台子 Agent 不该因为
    /// 「用户又说了一句话」就跟着死。
    fn spawn_background(
        &self,
        def: &Subagent,
        task: &str,
        child_task: &str,
        plan_step_id: Option<&str>,
    ) {
        let rt = self.rt.clone();
        let def_id = def.id.clone();
        let name = def.name.clone();
        let task = task.to_string();
        let title_task = task.clone();
        let task_for_child = child_task.to_string();
        let parent_session = self.parent_session_id.clone();
        let parent_endpoint = self.parent_endpoint.clone();
        let parent_model = self.parent_model.clone();
        let parent_mode = self.parent_mode;
        let availability = self.availability.clone();
        let web_enabled = self.web_enabled;
        let cancel = CancellationToken::new();
        // 起任务**之前**就登记：排队等并发名额的那一段也算「运行中」，
        // 用户要能在界面上看见它、把它停掉。
        let (_run_id, guard) = self.app.state::<crate::state::AppState>().begin_background_run(
            &parent_session,
            &def.id,
            &name,
            plan_step_id,
            cancel.clone(),
        );
        crate::deep::supervisor::background::emit_runs_changed(&self.app, &parent_session);
        // 停止之后要判断「是不是用户停的」——令牌给 run_child 之前先留一份。
        let stopped = cancel.clone();
        let event_app = self.app.clone();
        let event_session = parent_session.clone();

        tauri::async_runtime::spawn(async move {
            let result = crate::deep::supervisor::run::run_child(
                &rt,
                ChildRequest {
                    parent_session_id: &parent_session,
                    definition_id: &def_id,
                    task: &task_for_child,
                    title_task: &title_task,
                    parent_endpoint: &parent_endpoint,
                    parent_model: &parent_model,
                    parent_mode,
                    availability: &availability,
                    cancel,
                },
            )
            .await;

            // 这次运行到这里就结束了（不分成功/失败/取消）：登记撤掉，让界面
            // 把「运行中」那一行收起来。之后才是回灌和续聊。
            drop(guard);
            crate::deep::supervisor::background::emit_runs_changed(&event_app, &event_session);

            let (text, notice, ok, cancelled, error) = match result {
                Ok(o) => {
                    let ok = o.error.is_none() && !o.cancelled;
                    let (text, notice) = outcome_notice(&name, &task, &o);
                    (text, notice, ok, o.cancelled, o.error)
                }
                // 根本没跑起来（定义没了、闸门坏了、排队时被停了）：也要落一条
                // 通知，否则主对话永远等不到这个子 Agent 的任何回音。
                Err(e) => {
                    let msg = e.to_string();
                    if stopped.is_cancelled() {
                        // 排队阶段被用户停掉：这不是失败，措辞别让模型以为要补救。
                        (
                            format!("子 Agent「{name}」已经被停掉了。"),
                            NoticeMeta {
                                kind: "subagent".into(),
                                title: name.clone(),
                                status: "cancelled".into(),
                                task: Some(brief(&task, 200)),
                                usage: None,
                                report_path: None,
                                preview: None,
                                body: None,
                                error: None,
                            },
                            false,
                            true,
                            Some(msg),
                        )
                    } else {
                        (
                            format!("子 Agent「{name}」没有跑起来：{msg}"),
                            NoticeMeta {
                                kind: "subagent".into(),
                                title: name.clone(),
                                status: "failed".into(),
                                task: Some(brief(&task, 200)),
                                usage: None,
                                report_path: None,
                                preview: None,
                                body: None,
                                error: Some(msg.clone()),
                            },
                            false,
                            false,
                            Some(msg),
                        )
                    }
                }
            };
            crate::deep::supervisor::background::finish(
                event_app,
                crate::deep::supervisor::background::ChildNotice {
                    parent_session,
                    name,
                    text,
                    notice,
                    ok,
                    cancelled,
                    error,
                    web_enabled,
                },
            )
            .await;
        });
    }

    /// 派活时带了 `step_id`：必须对应计划里一个还没落定的步骤，并把这一步的
    /// 标题和完成标准带回来；没带 `step_id` 就返回 `None`。
    ///
    /// 这里只**核对**，不改状态——完成与否仍然由主模型按 `done_when` 判断，
    /// 再通过 `kivai_plan` 写回。自动把步骤标成完成等于替它撒谎。
    fn check_step(
        &self,
        ctx: &ToolCtx<'_>,
        id: Option<&str>,
    ) -> Result<Option<crate::plan::PlanStep>, ToolFailure> {
        let Some(id) = id else {
            return Ok(None);
        };
        let plan = ctx.plan.ok_or_else(|| {
            ToolFailure::failed(
                "现在没有执行计划，不能带 step_id。先用 `kivai_plan` 建计划，或者去掉 step_id。",
            )
        })?;
        let doc = plan
            .document()
            .ok_or_else(|| ToolFailure::failed("现在还没有计划，先调用 `kivai_plan`。"))?;
        let Some(step) = doc.steps.iter().find(|s| s.id == id) else {
            let ids: Vec<&str> = doc.steps.iter().map(|s| s.id.as_str()).collect();
            return Err(ToolFailure::failed(format!(
                "计划里没有 id 为「{id}」的步骤。现有的步骤 id：{}。\
                 只传计划里真实存在的 id，或者不带 step_id。",
                if ids.is_empty() {
                    "（没有）".to_string()
                } else {
                    ids.join("、")
                }
            )));
        };
        if matches!(
            step.status,
            crate::plan::StepStatus::Done | crate::plan::StepStatus::Skipped
        ) {
            return Err(ToolFailure::failed(format!(
                "计划步骤「{id}」已经落定了（{}），不用再派活。\
                 要新开一步就先更新计划。",
                step.status.as_str()
            )));
        }
        // 给计划步骤派活算「本轮碰过计划」：收尾核对该跑。
        plan.mark_touched();
        Ok(Some(step.clone()))
    }

    fn find(&self, name: &str) -> Result<&Subagent, ToolFailure> {
        let wanted = name.trim();
        self.defs
            .iter()
            .find(|d| d.name == wanted)
            .ok_or_else(|| {
                let names: Vec<&str> = self.defs.iter().map(|d| d.name.as_str()).collect();
                ToolFailure::failed(format!(
                    "这个项目里没有叫「{wanted}」的子 Agent。可用的有：{}。\
                     名字要逐字抄，先调 `list_subagents` 看一眼。",
                    if names.is_empty() {
                        "（一个都没有）".to_string()
                    } else {
                        names.join("、")
                    }
                ))
            })
    }
}

#[async_trait]
impl Tool for SpawnSubagent {
    fn name(&self) -> &str {
        "spawn_subagent"
    }

    fn is_local(&self) -> bool {
        false
    }

    fn required_mode(&self) -> PermissionMode {
        // 仅可查看下不派活：子 Agent 可能写文件、跑命令，而这一档主对话自己都不许。
        // 子 Agent 真正生效的档还会再取一次 `min(这一档, 定义天花板)`。
        PermissionMode::Default
    }

    fn risk(&self) -> Risk {
        // 它本身不落盘，但拉起来的子 Agent 可能跑命令、写文件。
        Risk::Execute
    }

    fn description(&self) -> &str {
        "把一个**独立、自包含**的任务交给这个项目里的某个子 Agent，拿回一份摘要（普通配置下等它跑完）。\
         结果很长时只给卡片和报告路径，细节用 `kivai_read_file` 读那个路径。\n\
         子 Agent **看不到这段对话**：任务里写清背景、目标、该交回什么。一次只派一件事；需要知道有哪些子 Agent 时先调 `list_subagents`。\n\
         它不能问用户：需要确认的动作只在完全权限下直接放行，其余档位会直接失败；也不能再派别的子 Agent。\n\
         带「允许后台运行」的派出去就立刻返回，跑完作为系统通知回到这段对话，那时再接着处理。\n\
         有执行计划时传 `step_id`（必须存在且未落定），这一步的标题和完成标准会自动附进任务交给它；完成仍由你核对 `done_when` 后用 `kivai_plan` 更新。\n\
         简单的问题自己做，不要为了用而用。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "子 Agent 的名字，和 `list_subagents` 里的一字不差。"
                },
                "task": {
                    "type": "string",
                    "description": "交给它的完整任务说明。它看不到对话历史，背景要在这里讲清。"
                },
                "step_id": {
                    "type": "string",
                    "description": "可选：这次派活对应当前计划里的哪一步。必须是计划里存在、\
                                   而且还没 done/skipped 的步骤 id。"
                }
            },
            "required": ["name", "task"]
        })
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let name = crate::tools::arg_str(args, "name")?;
        let task = crate::tools::arg_str(args, "task")?;
        let step_id = crate::tools::arg_str_opt(args, "step_id");
        let def = self.find(&name)?;
        let step = self.check_step(ctx, step_id.as_deref())?;
        let task_for_child = child_task(&task, step.as_ref());

        // 允许后台运行的：派出去就返回，收尾（回灌 + 续聊）在任务里自己做。
        if def.background_ok {
            self.spawn_background(def, &task, &task_for_child, step_id.as_deref());
            return Ok(format!(
                "已经把「{}」派到后台去做了，不占这一轮。{}\n\
                 它跑完之后结果会作为一条系统通知回到这段对话里，那时你再接着处理。\
                 现在可以先做别的，或者直接把当前这轮回答给用户。",
                def.name,
                step_note(step_id.as_deref())
            ));
        }

        // 同步派活：子 Agent 的取消令牌挂在父轮下面，用户按 Esc 停主对话时
        // 它一起停（父轮停了也没有人在等它的结果）。
        let cancel = ctx.cancel.child_token();
        let outcome = crate::deep::supervisor::run::run_child(
            &self.rt,
            ChildRequest {
                parent_session_id: &self.parent_session_id,
                definition_id: &def.id,
                task: &task_for_child,
                title_task: &task,
                parent_endpoint: &self.parent_endpoint,
                parent_model: &self.parent_model,
                parent_mode: self.parent_mode,
                availability: &self.availability,
                cancel,
            },
        )
        .await
        .map_err(|e| ToolFailure::failed(e.to_string()))?;

        Ok(format!(
            "{}{}",
            outcome_text(&def.name, &task, &outcome),
            step_note(step_id.as_deref())
        ))
    }
}

/// 真正交给子 Agent 的任务：带了计划步骤时，把步骤标题和完成标准放在开头。
///
/// 子 Agent 看不到主对话，也拿不到计划；不把这些写进任务，它只能靠主模型
/// 在 `task` 里碰巧转述到位。父会话里的显示与回执仍用原始 `task`。
fn child_task(task: &str, step: Option<&crate::plan::PlanStep>) -> String {
    match step {
        Some(step) => format!(
            "【当前计划步骤】{}：{}
完成标准（done_when）：{}

{}",
            step.id, step.title, step.done_when, task
        ),
        None => task.to_string(),
    }
}

/// 回执里那一句「这一步对应计划第几步」。只提醒，不替模型改状态。
fn step_note(step_id: Option<&str>) -> String {
    match step_id {
        Some(id) => format!(
            "\n这次派活对应计划步骤「{id}」。核对它的 done_when 之后，\
             用 `kivai_plan` 把整份计划更新。"
        ),
        None => String::new(),
    }
}

/// 给模型看的名单。**只列启用了的**——停用的定义派不出去，写进来只会让模型
/// 先试一次再被拒。
fn roster(defs: &[Subagent]) -> String {
    let enabled: Vec<&Subagent> = defs.iter().filter(|d| d.enabled).collect();
    if enabled.is_empty() {
        return "这个项目现在没有可用的子 Agent。".to_string();
    }
    let mut out = String::from("这个项目里可用的子 Agent：\n");
    for d in enabled {
        let model = if d.model.is_some() {
            "自己的模型"
        } else {
            "继承当前模型"
        };
        out.push_str(&format!(
            "- {}（{} 个工具，权限天花板 {}，{}{}）：{}\n",
            d.name,
            d.tools.len(),
            mode_label(&d.mode_ceiling),
            model,
            if d.background_ok {
                "，可后台"
            } else {
                ""
            },
            brief(&d.purpose, 120),
        ));
    }
    out.trim_end().to_string()
}

/// 子 Agent 交回来的结果，按结果分成三档写清楚。状态行之后紧跟一行用量
/// （输入/输出 token、工具调用次数、墙钟耗时）——放在前面是为了长结果被
/// 截断时不会把它一起裁掉。
///
/// - **短结果**（≤ [`REPORT_THRESHOLD_CHARS`]）：正文直接内联，不落文件，也
///   不再额外给一份卡片——同一份结果只出现一次。
/// - **长结果**：正文已经写成报告文件，这里只给一张卡片（状态、任务、路径、
///   [`PREVIEW_CHARS`] 字预览）。模型要具体细节时自己用 `kivai_read_file` 读，
///   不把全文塞回上下文。
/// - **落盘失败**：退回内联，按 16k 字截断并注明，完整正文仍在子会话里。
///
/// 成功和失败都用 `Ok` 交回：子 Agent 失败是**一次正常的信息**（它卡在哪、
/// 为什么），主模型要据此决定换个人、换说法还是自己做。只有「根本没跑起来」
/// （并发闸门坏了、定义没了）才走 `Err`。
fn outcome_text(name: &str, task: &str, outcome: &ChildOutcome) -> String {
    let mut out = if outcome.cancelled {
        format!("子 Agent「{name}」被取消了。")
    } else if let Some(err) = &outcome.error {
        format!("子 Agent「{name}」没有跑完：{err}")
    } else {
        format!("子 Agent「{name}」已完成。")
    };
    if !outcome.usage.is_empty() {
        out.push_str(&format!("\n用量：{}", outcome.usage));
    }

    let text = outcome.text.trim();
    if !text.is_empty() {
        if let Some(path) = &outcome.report_path {
            // 预览可能跨段；卡片要的是「一行开头」，换行折成空格。
            let head = preview(text, PREVIEW_CHARS).replace(['\n', '\r'], " ");
            out.push_str(&format!(
                "\n任务：{}\n报告：`{path}`\n开头：{head}\n\
                 （卡片只够判断相关性；要具体细节、行号或依据时，用 `kivai_read_file` \
                 读上面的报告，不要拿预览当全文。）",
                brief(task, 80),
            ));
        } else {
            out.push_str("\n\n");
            out.push_str(&clip_summary(text));
            if text.chars().count() > REPORT_THRESHOLD_CHARS {
                out.push_str(
                    "\n\n（报告没能落盘，上面是截断后的正文；完整内容在子会话里。）",
                );
            }
        }
    }

    if outcome.error.is_some() && !outcome.cancelled {
        out.push_str(
            "\n\n（上面的内容是它失败前已经交出来的部分。换一条路，或者自己接着做。）",
        );
    }
    out
}

/// 和 [`outcome_text`] 同源的界面摘要：正文是给模型看的，这里只放人看需要的
/// 状态、任务、用量、预览/短正文和报告路径。
fn outcome_meta(name: &str, task: &str, outcome: &ChildOutcome) -> NoticeMeta {
    let status = if outcome.cancelled {
        "cancelled"
    } else if outcome.error.is_some() {
        "failed"
    } else {
        "done"
    };
    let text = outcome.text.trim();
    let (preview_text, body) = if text.is_empty() {
        (None, None)
    } else if outcome.report_path.is_some() {
        (Some(preview(text, PREVIEW_CHARS)), None)
    } else {
        (None, Some(clip_summary(text)))
    };
    NoticeMeta {
        kind: "subagent".into(),
        title: name.to_string(),
        status: status.into(),
        task: Some(brief(task, 200)),
        usage: (!outcome.usage.is_empty()).then(|| outcome.usage.clone()),
        report_path: outcome.report_path.clone(),
        preview: preview_text,
        body,
        error: if outcome.cancelled {
            None
        } else {
            outcome.error.clone()
        },
    }
}

/// 后台通知一次产出两样：给模型回放的正文，和给界面事件行的结构化摘要。
fn outcome_notice(name: &str, task: &str, outcome: &ChildOutcome) -> (String, NoticeMeta) {
    (outcome_text(name, task, outcome), outcome_meta(name, task, outcome))
}

fn mode_label(raw: &str) -> &str {
    match raw {
        "read_only" => "仅可查看",
        "full" => "完全权限",
        _ => "默认权限",
    }
}

/// 截一段用途说明。按字符切，避免把中文切成半个字。
fn brief(text: &str, max: usize) -> String {
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        return one_line;
    }
    let mut out: String = one_line.chars().take(max).collect();
    out.push('…');
    out
}

/// 子 Agent 名单那一段 system prompt。
///
/// 和名单工具说的是同一件事，但这里只给**启用了的**定义，并附带「什么时候该用」
/// 的判据。放在单独一个函数里是因为它属于提示词，不属于工具声明——两处措辞
/// 同步改，工具名以 [`defs::BLOCKED_TOOLS`] 为准（子 Agent 不能再派子 Agent）。
pub fn prompt_section(defs: &[Subagent]) -> Option<String> {
    let enabled: Vec<&Subagent> = defs.iter().filter(|d| d.enabled).collect();
    if enabled.is_empty() {
        return None;
    }
    let mut out = String::from(
        "## 子 Agent\n\n\
         这个项目里配了几个子 Agent，可以把独立的活儿交给它们。\
         它们**看不到这段对话**，只拿到你在 `spawn_subagent` 里写的任务说明，\
         跑完交回一份摘要（默认开头是「结论 / 关键文件 / 改动 / 问题」，\
         职责里指定了交回结构的按职责来）；结果较长时写成项目里的报告文件，\
         你只拿到卡片、用量和路径，细节用 `kivai_read_file` 读。\
         它们不能问用户（需要确认的动作只在完全权限下直接放行，其余档位直接失败），也不能再派别人。\n\n",
    );
    for d in enabled {
        out.push_str(&format!(
            "- **{}**：{}（权限天花板：{}{}）\n",
            d.name,
            brief(&d.purpose, 200),
            mode_label(&d.mode_ceiling),
            if d.background_ok { "，可在后台跑" } else { "" },
        ));
    }
    out.push_str(
        "\n值得派：任务**独立**、**自包含**（不依赖这轮对话刚说的细节）、\
         会读很多文件或跑很久。简单的、要和用户来回确认的、和当前轮紧密相关的，自己做。\n\n\
         任务说明写清背景、目标、该交回什么；一次只派一件；\
         名字逐字用上面这些，或先调 `list_subagents`。\n\n\
         标了「可在后台跑」的派出去就返回；跑完后结果作为系统通知回到这段对话，\
         那时再接着处理。其余的要等它跑完。\n\n\
         多步方案还没摸清现状或步骤时，可以先派只读的规划/调研类子 Agent\
         （比如名单里的「方案规划」）：任务里写清目标、已知约束和要回答的问题，\
         让它交回分步建议、关键文件和风险。方案较长时会落成报告文件，\
         先按卡片路径用 `kivai_read_file` 读全文，再由你整理成正式计划\
         （有 `kivai_plan` 时用 `kivai_plan` 写回），再派活或动手；\
         子 Agent 看不到这段对话和计划，也不会替你改计划状态。",
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(name: &str, enabled: bool) -> Subagent {
        Subagent {
            id: format!("id-{name}"),
            project_ids: vec!["p-1".into()],
            name: name.into(),
            purpose: "只读审查代码改动，按文件给出结论".into(),
            endpoint_id: None,
            model: None,
            tools: vec!["kivai_read_file".into()],
            mode_ceiling: "read_only".into(),
            background_ok: false,
            read_project_docs: true,
            enabled,
            built_in: false,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn roster_only_lists_enabled_definitions() {
        let text = roster(&[def("审查", true), def("停用的", false)]);
        assert!(text.contains("审查"));
        assert!(!text.contains("停用的"));
        assert!(text.contains("仅可查看"));
    }

    /// 「允许后台运行」要在**模型看得到的地方**标出来：名单和提示词是它决定
    /// 「派出去要不要等」的唯一依据，漏标会让它以为每个都得等。
    #[test]
    fn roster_marks_background_capable_agents() {
        let mut d = def("后台审查", true);
        d.background_ok = true;
        let text = roster(&[d]);
        assert!(text.contains("可后台"), "{text}");
        assert!(text.contains("后台审查"));
    }

    #[test]
    fn empty_roster_and_prompt_are_absent() {
        assert!(roster(&[]).contains("没有可用"));
        assert!(prompt_section(&[def("停用的", false)]).is_none());
    }

    #[test]
    fn a_failed_child_keeps_its_partial_summary() {
        let o = ChildOutcome {
            text: "看到一半".into(),
            report_path: None,
            error: Some("模型超时".into()),
            cancelled: false,
            usage: String::new(),
        };
        let text = outcome_text("审查", "看改动", &o);
        assert!(text.contains("没有跑完"));
        assert!(text.contains("看到一半"));
        assert!(text.contains("失败前"));
    }

    /// 短结果是唯一一份：正文直接内联，不出现路径，也不额外加一张卡片。
    #[test]
    fn a_short_result_is_inlined_without_a_card() {
        let o = ChildOutcome {
            text: "结论：可以合并。".into(),
            report_path: None,
            error: None,
            cancelled: false,
            usage: String::new(),
        };
        let text = outcome_text("审查", "看改动", &o);
        assert!(text.contains("结论：可以合并。"));
        assert!(!text.contains("报告："), "{text}");
    }

    /// 长结果只给卡片：路径、任务和预览都在，但正文不能整段再回一遍。
    #[test]
    fn a_long_result_becomes_a_card_not_the_whole_body() {
        let o = ChildOutcome {
            text: format!("结论：没问题。\n\n{}", "过程".repeat(2000)),
            report_path: Some(".kivai/subagent-results/p/2026-x.md".into()),
            error: None,
            cancelled: false,
            usage: String::new(),
        };
        let text = outcome_text("审查", "看改动", &o);
        assert!(text.contains("任务：看改动"), "{text}");
        assert!(
            text.contains("报告：`.kivai/subagent-results/p/2026-x.md`"),
            "{text}"
        );
        assert!(text.contains("开头：结论：没问题。"), "{text}");
        assert!(text.contains("kivai_read_file"), "{text}");
        assert!(!text.contains(&"过程".repeat(1000)), "卡片不该带全文");
    }

    /// 长结果但落盘失败：退回内联，并说明为什么看到的是截断正文。
    #[test]
    fn a_long_result_without_a_report_falls_back_to_inline() {
        let o = ChildOutcome {
            text: "结论：可以。\n".to_string() + &"依据".repeat(REPORT_THRESHOLD_CHARS),
            report_path: None,
            error: None,
            cancelled: false,
            usage: String::new(),
        };
        let text = outcome_text("审查", "看改动", &o);
        assert!(text.contains("结论：可以。"));
        assert!(text.contains("报告没能落盘"));
    }

    /// 用量紧跟状态行，长结果变卡片也还在。
    #[test]
    fn usage_follows_the_status_line_and_survives_a_card() {
        let o = ChildOutcome {
            text: format!("结论：没问题。\n\n{}", "过程".repeat(2000)),
            report_path: Some(".kivai/subagent-results/p/2026-x.md".into()),
            error: None,
            cancelled: false,
            usage: "输入 1.2K / 输出 300 token · 2 次工具调用 · 用时 5 秒".into(),
        };
        let text = outcome_text("审查", "看改动", &o);
        let status_at = text.find("已完成").expect("状态行");
        let usage_at = text.find("用量：").expect("用量行");
        assert!(status_at < usage_at, "{text}");
        assert!(text.contains("2 次工具调用"), "{text}");
    }

    /// 带 step_id 派活时，子 Agent 的任务开头要带步骤标题和完成标准；
    /// 不带时原样返回，不凭空多出空行或标题。
    /// 方案规划是单向顾问：提示词要说明它只给建议，计划仍由主模型写。
    #[test]
    fn prompt_section_routes_planning_through_kivai_plan() {
        let text = prompt_section(&[def("方案规划", true)]).unwrap();
        assert!(text.contains("方案规划"), "{text}");
        assert!(text.contains("kivai_plan"), "{text}");
        assert!(text.contains("不会替你改计划状态"), "{text}");
    }

    #[test]
    fn child_task_carries_plan_step_title_and_done_when() {
        use crate::plan::{PlanStep, StepStatus};

        let step = PlanStep {
            id: "s2".into(),
            title: "补单元测试".into(),
            done_when: "cargo test 全绿".into(),
            status: StepStatus::Pending,
            note: None,
            covers: vec![],
            blocked: None,
        };
        let text = child_task("把新增分支的测试补上", Some(&step));
        assert!(text.starts_with("【当前计划步骤】s2：补单元测试"), "{text}");
        assert!(text.contains("完成标准（done_when）：cargo test 全绿"), "{text}");
        assert!(text.ends_with("把新增分支的测试补上"), "{text}");
        assert_eq!(child_task("只做这件事", None), "只做这件事");
    }

    #[test]
    fn empty_usage_adds_no_line() {
        let o = ChildOutcome {
            text: "结论：可以。".into(),
            report_path: None,
            error: None,
            cancelled: false,
            usage: String::new(),
        };
        assert!(!outcome_text("审查", "看改动", &o).contains("用量："));
    }

    #[test]
    fn notice_meta_matches_short_long_and_failed_outcomes() {
        // 短结果：正文给展开看，没有预览也没有报告。
        let short = ChildOutcome {
            text: "结论：可以合并。".into(),
            report_path: None,
            error: None,
            cancelled: false,
            usage: "输入 1.2K / 输出 300 token".into(),
        };
        let m = outcome_meta("审查", "看改动", &short);
        assert_eq!(m.kind, "subagent");
        assert_eq!(m.title, "审查");
        assert_eq!(m.status, "done");
        assert_eq!(m.task.as_deref(), Some("看改动"));
        assert_eq!(m.usage.as_deref(), Some("输入 1.2K / 输出 300 token"));
        assert_eq!(m.body.as_deref(), Some("结论：可以合并。"));
        assert!(m.preview.is_none());
        assert!(m.report_path.is_none());
        assert!(m.error.is_none());

        // 长结果有报告：只给预览和路径，全文留在报告里。
        let long = ChildOutcome {
            text: format!("结论：没问题。\n\n{}", "过程".repeat(2000)),
            report_path: Some(".kivai/subagent-results/p/2026-x.md".into()),
            error: None,
            cancelled: false,
            usage: String::new(),
        };
        let m = outcome_meta("审查", "看改动", &long);
        assert!(m.body.is_none(), "长结果不该把全文塞进消息事件");
        assert!(m.preview.as_deref().is_some_and(|p| p.starts_with("结论：没问题。")));
        assert_eq!(m.report_path.as_deref(), Some(".kivai/subagent-results/p/2026-x.md"));

        // 失败与取消：状态分开，取消不挂错误。
        let failed = ChildOutcome {
            text: String::new(),
            report_path: None,
            error: Some("模型超时".into()),
            cancelled: false,
            usage: String::new(),
        };
        let m = outcome_meta("审查", "看改动", &failed);
        assert_eq!(m.status, "failed");
        assert_eq!(m.error.as_deref(), Some("模型超时"));

        let cancelled = ChildOutcome {
            text: "看到一半".into(),
            report_path: None,
            error: Some("子 Agent 被取消了。".into()),
            cancelled: true,
            usage: String::new(),
        };
        let m = outcome_meta("审查", "看改动", &cancelled);
        assert_eq!(m.status, "cancelled");
        assert!(m.error.is_none());
        assert_eq!(m.body.as_deref(), Some("看到一半"));
    }
}
