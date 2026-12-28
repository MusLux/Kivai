//! `kivai_ui_act` —— 唯一会**动界面**的那个 UI 工具：聚焦、点击、设值、发按键。
//!
//! ## 聚焦不问；其余按窗口、按轮放行
//!
//! `focus_window` 只是把窗口带到前台，不动任何控件——`gate` 直接放行。
//! 点击 / 设值 / 发按键要给确认框，框上有「本轮都允许操作这个窗口」：同一个窗口
//! （标题 + PID）里的连续动作只问第一次，换窗口照问。这是用户 2026-10-21 定的
//! 放宽——放行的是**窗口身份**，不是「操作界面」这个笼统的类别。
//!
//! 永远没有 `persist`（跨轮「总是允许」）：窗口关掉之后同一个标题可能属于另一个
//! 进程，跨轮放行没有可靠的身份。
//!
//! ## 确认框与执行必须是同一个身份
//!
//! `ask()` **不调用 UI Automation**：UIA 是阻塞的 COM API，不能塞进同步的
//! `ask()` 里。它只把模型给的目标**原样**摆出来（窗口标题、PID、控件条件、
//! 要输入的值/按键），并说明执行时会用同一套精确匹配重新找。
//!
//! 因为匹配是逐字相等的，框里描述的那一份和执行时找到的那一份是同一个身份；
//! 找不到或者找到多个就失败，**绝不退而求其次点别的控件**。
//!
//! ## 动作怎么落地
//!
//! - **click**：依次看控件支持哪个程序化模式（Invoke / SelectionItem / Toggle /
//!   Legacy 默认动作）。只调用**第一个可用**的那个，调用失败就失败——不会接着
//!   试下一个或改点鼠标，避免同一个动作被执行两次。一个模式都不支持才走鼠标
//!   兜底：先把目标窗口带到前台、确认它真的在前台、控件可见，再点控件中心。
//! - **set_value**：只走 Value 模式。只读或不支持就失败，**不用键盘兜底**——
//!   在错误的位置打字比失败糟。
//! - **send_keys**：`send_keys` 自己会先聚焦；固定 20ms 间隔。中文走 Unicode
//!   注入，但 IME/自绘输入框可能收不到，失败时如实说。
//! - **focus_window**：`set_focus()`；不行就恢复窗口（WindowPattern → Normal）
//!   再试一次。

use super::super::{ConfirmationPolicy, Risk, Tool, ToolCtx, ToolLimits};
use super::super::super::confirm::{Ask, Gate, GrantKey, RoundGrant};
use super::super::super::policy::ToolFailure;
use super::{
    ControlQuery, WindowQuery, ask_of, find_control, find_window, limits, parse_control_arg,
    parse_window_query, timeout_of, with_ui,
};
use serde_json::{Value, json};
use std::time::Duration;
use uiautomation::UIElement;
use uiautomation::patterns::{
    UIInvokePattern, UILegacyIAccessiblePattern, UIScrollItemPattern, UISelectionItemPattern,
    UITogglePattern, UIValuePattern, UIWindowPattern,
};
use uiautomation::types::WindowVisualState;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

pub struct Act;

/// 一次界面动作。`gate` / `ask` / `run` 都从 [`Act::parse`] 出来，不各自解析。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActPlan {
    pub action: UiAction,
    pub window: WindowQuery,
    pub control: Option<ControlQuery>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    FocusWindow,
    Click,
    SetValue(String),
    SendKeys(String),
}

impl Act {
    /// 解析参数。失败全是 `Failed`：改一改就能成，不是「永远不许」。
    pub fn parse(args: &Value) -> Result<ActPlan, ToolFailure> {
        let action_raw = super::super::arg_str(args, "action")?;
        let action_lower = action_raw.to_lowercase();
        let window = parse_window_query(args)?;
        let control = parse_control_arg(args)?;

        let has_value = args.get("value").is_some_and(|v| !v.is_null());
        let has_keys = args.get("keys").is_some_and(|v| !v.is_null());

        let action = match action_lower.as_str() {
            "focus_window" => {
                if control.is_some() {
                    return Err(ToolFailure::failed(
                        "focus_window 不接受 control：它只把整个窗口带到前台。\
                         要点某个控件请用 click。",
                    ));
                }
                reject_extra(args, &["value", "keys"], "focus_window")?;
                UiAction::FocusWindow
            }
            "click" => {
                if control.is_none() {
                    return Err(ToolFailure::failed(
                        "click 必须给 control（至少 name、automation_id、path 之一）。\
                         先用 kivai_ui_controls 列出控件。",
                    ));
                }
                reject_extra(args, &["value", "keys"], "click")?;
                UiAction::Click
            }
            "set_value" => {
                if control.is_none() {
                    return Err(ToolFailure::failed(
                        "set_value 必须给 control（至少 name、automation_id、path 之一）。",
                    ));
                }
                if has_keys {
                    return Err(ToolFailure::failed(
                        "set_value 不用 keys；要按键请用 send_keys。\
                         一次只做一件事，确认框里才看得清。",
                    ));
                }
                let Some(value) = args.get("value") else {
                    return Err(ToolFailure::failed(
                        "set_value 缺参数 value。允许空字符串（表示清空输入框）。",
                    ));
                };
                let Some(value) = value.as_str() else {
                    return Err(ToolFailure::failed(format!(
                        "value 该是一个字符串，收到的是 {value}。"
                    )));
                };
                if value.len() > limits::VALUE_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "value 有 {} 字节，太长了（上限 {}）。分几次设，或者确认真的需要这么多。",
                        value.len(),
                        limits::VALUE_BYTES
                    )));
                }
                UiAction::SetValue(value.to_string())
            }
            "send_keys" => {
                if has_value {
                    return Err(ToolFailure::failed(
                        "send_keys 不用 value；要给输入框设值请用 set_value。",
                    ));
                }
                let Some(keys) = args.get("keys") else {
                    return Err(ToolFailure::failed(
                        "send_keys 缺参数 keys。例如 \"{enter}\"、\"{ctrl}a\"、\"你好\"。",
                    ));
                };
                let Some(keys) = keys.as_str() else {
                    return Err(ToolFailure::failed(format!(
                        "keys 该是一个字符串，收到的是 {keys}。"
                    )));
                };
                if keys.is_empty() {
                    return Err(ToolFailure::failed(
                        "keys 是空的。要给输入框清空请用 set_value 设一个空字符串；\
                         要发一个空格就写一个空格。",
                    ));
                }
                if keys.len() > limits::KEYS_BYTES {
                    return Err(ToolFailure::failed(format!(
                        "keys 有 {} 字节，太长了（上限 {}）。",
                        keys.len(),
                        limits::KEYS_BYTES
                    )));
                }
                UiAction::SendKeys(keys.to_string())
            }
            _ => {
                return Err(ToolFailure::failed(format!(
                    "不认识的 action「{action_raw}」。可用的是：focus_window（把窗口带到前台）、\
                     click（点控件）、set_value（给控件设值）、send_keys（发按键/文字）。\
                     动作名大小写不敏感。"
                )));
            }
        };

        let timeout = timeout_of(args, limits::ACT_TIMEOUT, limits::TIMEOUT_MAX);
        Ok(ActPlan {
            action,
            window,
            control,
            timeout,
        })
    }

    /// 摆给用户看的那一份。**不碰 UI Automation。**
    ///
    /// 这里绝不查询「现在那个控件长什么样」：`ask()` 是同步的，而 UIA 是阻塞的
    /// COM 调用，硬塞进来会卡住整个确认流程。所以它只展示模型给的目标，并明确
    /// 写着「执行时会用同一套条件重新找，找不到就失败」。
    pub fn brief_of(plan: &ActPlan) -> Ask {
        let summary = match &plan.action {
            UiAction::FocusWindow => {
                format!("把窗口「{}」带到前台{}", plan.window.title, pid_suffix(&plan.window))
            }
            UiAction::Click => format!(
                "点击窗口「{}」里的控件{}",
                plan.window.title,
                control_suffix(plan.control.as_ref())
            ),
            UiAction::SetValue(_) => format!(
                "在窗口「{}」里给控件{}设值",
                plan.window.title,
                control_suffix(plan.control.as_ref())
            ),
            UiAction::SendKeys(_) => match plan.control.as_ref() {
                Some(_) => format!(
                    "向窗口「{}」里的控件{}发送按键/文字",
                    plan.window.title,
                    control_suffix(plan.control.as_ref())
                ),
                None => format!("向窗口「{}」发送按键/文字", plan.window.title),
            },
        };

        let mut preview = String::new();
        preview.push_str(&format!("目标窗口：{:?}\n", plan.window.title));
        preview.push_str(&match plan.window.pid {
            Some(pid) => format!("PID：{pid}\n"),
            None => "PID：未指定（只按标题唯一匹配；同名窗口有多个会失败）\n".to_string(),
        });
        if let Some(control) = &plan.control {
            preview.push_str(&format!("控件条件：{}\n", control.label()));
            preview.push_str(
                "匹配方式：逐字一致（大小写不敏感）。执行时会用这同一套条件重新找；\
                 找不到或找到多个就失败，不会替换成别的控件。\n",
            );
        }
        preview.push_str(&format!("动作：{}\n", action_name(&plan.action)));
        preview.push_str(&format!("执行方式：{}\n", execution_note(&plan.action)));

        match &plan.action {
            UiAction::SetValue(value) => {
                preview.push_str(
                    "\n新值（会逐字填进去，旧值会被整份替换；换行和空格都算内容）：\n",
                );
                if value.is_empty() {
                    preview.push_str("（空字符串：会把输入框清空）\n");
                } else {
                    preview.push_str(value);
                    preview.push('\n');
                }
            }
            UiAction::SendKeys(keys) => {
                preview.push_str(
                    "\n按键/文字（逐字发送；{} 是特殊键语法，例如 {Enter}、{Ctrl}a、{Esc}）：\n",
                );
                preview.push_str(keys);
                preview.push('\n');
            }
            UiAction::FocusWindow | UiAction::Click => {}
        }

        ask_of(summary, preview, grant_of(plan))
    }
}

/// 这一次动作的「本轮都允许」范围。
///
/// 按**窗口身份**放行（标题折小写 + PID），不是按动作类型：同一个窗口里的连续
/// 点击/输入才算「同一类事」。`focus_window` 不经过确认框，所以没有 grant。
fn grant_of(plan: &ActPlan) -> Option<RoundGrant> {
    match plan.action {
        UiAction::FocusWindow => None,
        _ => Some(RoundGrant {
            key: GrantKey::Scope(format!(
                "ui:{}|{}",
                plan.window.title.to_lowercase(),
                plan.window
                    .pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "-".to_string())
            )),
            label: "本轮都允许操作这个窗口",
        }),
    }
}

fn pid_suffix(window: &WindowQuery) -> String {
    match window.pid {
        Some(pid) => format!("（pid {pid}）"),
        None => String::new(),
    }
}

fn control_suffix(control: Option<&ControlQuery>) -> String {
    let Some(control) = control else {
        return "（按条件匹配）".to_string();
    };
    if let Some(name) = &control.name {
        format!("「{name}」")
    } else if let Some(id) = &control.automation_id {
        format!("（AutomationId={id}）")
    } else if let Some(path) = &control.path {
        format!(
            "（path=[{}]）",
            path.iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",")
        )
    } else {
        "（按条件匹配）".to_string()
    }
}

fn action_name(action: &UiAction) -> &'static str {
    match action {
        UiAction::FocusWindow => "把窗口带到前台",
        UiAction::Click => "点击控件",
        UiAction::SetValue(_) => "给控件设值",
        UiAction::SendKeys(_) => "发送按键/文字",
    }
}

fn execution_note(action: &UiAction) -> &'static str {
    match action {
        UiAction::FocusWindow => "只把窗口切到前台，不点任何控件。",
        UiAction::Click => {
            "优先用控件自己的 Invoke / 选择 / 切换 / 默认动作；都不支持时先把目标窗口\
             带到前台，确认它真的在前台，再点控件可见区域的中心。"
        }
        UiAction::SetValue(_) => {
            "只走控件的 Value 模式；控件只读或没有 Value 模式就失败，不会改用键盘。"
        }
        UiAction::SendKeys(_) => {
            "先聚焦目标（给了控件就聚焦控件，否则聚焦窗口），再按 20ms 间隔逐字发送；\
             中文按 Unicode 注入。"
        }
    }
}

fn reject_extra(args: &Value, keys: &[&str], action: &str) -> Result<(), ToolFailure> {
    for key in keys {
        if args.get(*key).is_some_and(|v| !v.is_null()) {
            return Err(ToolFailure::failed(format!(
                "{action} 不接受参数 {key}。一次只做一件事，参数别混着给。"
            )));
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl Tool for Act {
    fn name(&self) -> &'static str {
        "kivai_ui_act"
    }

    fn group(&self) -> Option<&str> {
        Some("ui")
    }

    fn group_label(&self) -> Option<&str> {
        Some("窗口与控件")
    }

    fn description(&self) -> &'static str {
        "对正在运行的 Windows 应用做**一个**动作：focus_window 切前台（不弹确认框）；\
         click、set_value、send_keys 会弹，框上有「本轮都允许操作这个窗口」——\
         同一窗口这一轮只问第一次，换窗口照问，没有「总是允许」。\
         字段逐字匹配（大小写不敏感）：先用 kivai_ui_windows /\
         kivai_ui_controls 列出来照抄，不要猜；找不到或多个匹配就失败，绝不换控件。\
         click 优先用控件自己的程序化动作，都不支持才点中心；set_value 只走 \
         Value 模式；send_keys 的 {} 是特殊键语法（{Enter}、{Ctrl}a），中文按 Unicode \
         注入，IME/自绘输入框可能收不到。\
         没有截图、坐标点击、右键/双击/滚动。一次一个动作，做完再列一次确认结果。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["focus_window", "click", "set_value", "send_keys"],
                    "description": "要做的一个动作。focus_window 只带窗口；\
                                    click/set_value 必须带 control；send_keys 的 control 可选。"
                },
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
                    "description": "要操作的控件，至少给 name、automation_id、path 之一。\
                                   执行时用同一套条件重新精确匹配。",
                    "properties": {
                        "name": { "type": "string" },
                        "control_type": {
                            "type": "string",
                            "description": "UI Automation 的英文类型名，如 Button、Edit、MenuItem。"
                        },
                        "automation_id": { "type": "string" },
                        "class_name": { "type": "string" },
                        "path": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "description": "从窗口根开始的子控件下标路径，最多 12 段。"
                        }
                    }
                },
                "value": {
                    "type": "string",
                    "description": "set_value 的完整新值（整份替换旧值），可空串=清空。\
                                    最多 4 KB。"
                },
                "keys": {
                    "type": "string",
                    "description": "send_keys 的按键/文字，逐字发送。{} 是特殊键语法：\
                                    {Enter}、{Esc}、{Tab}、{Ctrl}a、{enter 3}。最多 2 KB。"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "毫秒；默认 10000，上限 30000。"
                }
            },
            "required": ["action", "window"]
        })
    }

    fn risk(&self) -> Risk {
        // 它会让这台电脑上正在跑的程序**做事**。
        Risk::Execute
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    /// `focus_window` 直接放行，其余照问——所以是 `PerCall`。
    fn confirmation(&self) -> ConfirmationPolicy {
        ConfirmationPolicy::PerCall
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            timeout: Some(limits::ACT_TIMEOUT),
            max_timeout: Some(limits::TIMEOUT_MAX),
            ..ToolLimits::default()
        }
    }

    /// `focus_window` 直接放行；其余照问。
    ///
    /// 判据和 `ask()` 用的是**同一次** [`Act::parse`]，所以「框里描述的那一份」
    /// 和「跑起来的那一份」不会分家。`focus_window` 只是把窗口带到前台，不点任何
    /// 控件、不输入任何东西，所以它不需要用户点头（用户 2026-10-21 定的）。
    fn gate(&self, args: &Value, _ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
        let plan = Self::parse(args)?;
        match plan.action {
            UiAction::FocusWindow => Ok(Gate::Pass),
            _ => Ok(Gate::Ask(Self::brief_of(&plan))),
        }
    }

    fn ask(&self, args: &Value, _ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        Ok(Self::brief_of(&Self::parse(args)?))
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let plan = Self::parse(args)?;
        let timeout = plan.timeout;
        with_ui(timeout, ctx.cancel.clone(), move |auto, cancel| {
            execute(auto, &plan, cancel)
        })
        .await
    }
}

fn execute(
    auto: &uiautomation::UIAutomation,
    plan: &ActPlan,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, ToolFailure> {
    if cancel.is_cancelled() {
        return Err(ToolFailure::failed(super::INTERRUPTED));
    }
    let (window, window_info) = find_window(auto, &plan.window)?;

    match &plan.action {
        UiAction::FocusWindow => focus_window(&window),
        UiAction::Click => {
            let query = required_control(plan)?;
            let (element, info) =
                find_control(auto, &window, &window_info.title, query, cancel)?;
            click_control(&window, &element, plan, &info, cancel)
        }
        UiAction::SetValue(value) => {
            let query = required_control(plan)?;
            let (element, info) =
                find_control(auto, &window, &window_info.title, query, cancel)?;
            set_value(&element, &info, value)
        }
        UiAction::SendKeys(keys) => match plan.control.as_ref() {
            Some(query) => {
                let (element, info) =
                    find_control(auto, &window, &window_info.title, query, cancel)?;
                send_keys_to_control(&element, &info, keys)
            }
            None => send_keys_to_window(&window, keys),
        },
    }
}

fn required_control(plan: &ActPlan) -> Result<&ControlQuery, ToolFailure> {
    plan.control.as_ref().ok_or_else(|| {
        ToolFailure::failed(
            "这次动作缺少 control。先用 kivai_ui_controls 列出控件再操作。",
        )
    })
}

fn focus_window(window: &UIElement) -> Result<String, ToolFailure> {
    if window.set_focus().is_ok() {
        return Ok("已把窗口带到前台。".to_string());
    }
    // 最小化的窗口有时第一次 set_focus 不成功：先用 WindowPattern 恢复成 Normal，
    // 再试一次。没有 WindowPattern 就保持原样。
    if let Ok(pattern) = window.get_pattern::<UIWindowPattern>() {
        let _ = pattern.set_window_visual_state(WindowVisualState::Normal);
    }
    window.set_focus().map_err(|e| {
        ToolFailure::failed(format!(
            "没能把窗口带到前台（{e}）。它可能已经关掉、最小化到了托盘，\
             或者权限级别比 Kivai 高（比如以管理员运行的应用）。"
        ))
    })?;
    Ok("已恢复窗口并带到前台。".to_string())
}

fn click_control(
    window: &UIElement,
    element: &UIElement,
    plan: &ActPlan,
    info: &super::ElementInfo,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, ToolFailure> {
    if !info.enabled {
        return Err(ToolFailure::failed(
            "控件现在是禁用状态，点了也不会有反应。先处理让它可以用的条件（比如先勾选\
             某个选项、等加载完）。",
        ));
    }
    if cancel.is_cancelled() {
        return Err(ToolFailure::failed(super::INTERRUPTED));
    }

    // 只尝试**第一个可用**的程序化模式，而且只调用一次。
    //
    // 不逐个「失败就换下一个」的原因：调用报错时无法确定动作有没有已经发生，
    // 接着换一种方式可能把同一个动作做两次（比如点了两次「发送」）。宁可失败。
    if element.get_pattern::<UIInvokePattern>().is_ok() {
        return match element
            .get_pattern::<UIInvokePattern>()
            .map_err(|e| ToolFailure::failed(format!("拿不到 Invoke 模式（{e}）。")))?
            .invoke()
        {
            Ok(()) => Ok("已点击控件（用控件自己的 Invoke 动作）。".to_string()),
            Err(e) => Err(ToolFailure::failed(format!(
                "控件的 Invoke 动作调用失败（{e}）。没有改点鼠标，避免同一个动作被执行两次；\
                 先列一次控件确认它现在是什么状态。"
            ))),
        };
    }
    if element.get_pattern::<UISelectionItemPattern>().is_ok() {
        return match element
            .get_pattern::<UISelectionItemPattern>()
            .map_err(|e| ToolFailure::failed(format!("拿不到选择模式（{e}）。")))?
            .select()
        {
            Ok(()) => Ok(
                "已点击控件（用控件的选择动作；它可能变成选中状态，而不是触发一次点击）。"
                    .to_string(),
            ),
            Err(e) => Err(ToolFailure::failed(format!(
                "控件的选择动作调用失败（{e}）。没有改点鼠标，避免同一个动作被执行两次。"
            ))),
        };
    }
    if element.get_pattern::<UITogglePattern>().is_ok() {
        return match element
            .get_pattern::<UITogglePattern>()
            .map_err(|e| ToolFailure::failed(format!("拿不到切换模式（{e}）。")))?
            .toggle()
        {
            Ok(()) => Ok(
                "已点击控件（用控件的切换动作；勾选状态应该已经翻转，列一次可以确认）。"
                    .to_string(),
            ),
            Err(e) => Err(ToolFailure::failed(format!(
                "控件的切换动作调用失败（{e}）。没有改点鼠标，避免同一个动作被执行两次。"
            ))),
        };
    }
    if element.get_pattern::<UILegacyIAccessiblePattern>().is_ok() {
        return match element
            .get_pattern::<UILegacyIAccessiblePattern>()
            .map_err(|e| ToolFailure::failed(format!("拿不到旧式辅助功能模式（{e}）。")))?
            .do_default_action()
        {
            Ok(()) => Ok("已点击控件（用控件的默认动作）。".to_string()),
            Err(e) => Err(ToolFailure::failed(format!(
                "控件的默认动作调用失败（{e}）。没有改点鼠标，避免同一个动作被执行两次。"
            ))),
        };
    }

    mouse_fallback(window, element, plan, info)
}

/// 鼠标兜底：只在控件没有任何程序化模式时走。
///
/// 安全前提是按顺序检查、任一条不成立就失败：
/// 1. 控件不在屏幕外（在的话先试滚动到可见）；
/// 2. 目标窗口在前台（先把窗口 set_focus，再读 `GetForegroundWindow` 核对）；
/// 3. 控件现在仍然可见。
///
/// 不核对前台就点坐标，可能点到压在它上面的另一个窗口——那是不可逆的误操作。
fn mouse_fallback(
    window: &UIElement,
    element: &UIElement,
    _plan: &ActPlan,
    info: &super::ElementInfo,
) -> Result<String, ToolFailure> {
    if info.offscreen || element.is_offscreen().unwrap_or(true) {
        if let Ok(pattern) = element.get_pattern::<UIScrollItemPattern>() {
            let _ = pattern.scroll_into_view();
        }
        std::thread::sleep(Duration::from_millis(100));
        if element.is_offscreen().unwrap_or(true) {
            return Err(ToolFailure::failed(
                "控件在屏幕外，滚动之后仍然不可见，所以没有点。先用 kivai_ui_controls \
                 看看它的位置，或者换一个可见的控件。",
            ));
        }
    }

    focus_window(window)?;
    // 前台切换不是瞬时的：给它一点时间，再核对。
    std::thread::sleep(Duration::from_millis(80));
    if !window_is_foreground(window)? {
        return Err(ToolFailure::failed(
            "目标窗口没能切到前台（可能被系统限制，或者被别的窗口抢了焦点），\
             所以没有点鼠标——否则可能点到别的窗口上。可以先用 kivai_ui_act 的 \
             focus_window 单独把它带到前台，再点。",
        ));
    }
    if element.is_offscreen().unwrap_or(true) {
        return Err(ToolFailure::failed(
            "窗口到了前台，但控件现在不可见，所以没有点。",
        ));
    }

    element.click().map_err(|e| {
        ToolFailure::failed(format!(
            "控件不支持任何程序化动作，鼠标兜底也失败了（{e}）。界面可能已经变了；\
             重新列一次控件再判断。"
        ))
    })?;
    Ok("已点击控件（控件不支持程序化动作，已把窗口带到前台，点了控件可见区域的中心）。"
        .to_string())
}

fn window_is_foreground(window: &UIElement) -> Result<bool, ToolFailure> {
    let handle = window.get_native_window_handle().map_err(|e| {
        ToolFailure::failed(format!("读不到目标窗口的句柄（{e}），没法确认它在前台。"))
    })?;
    if handle.is_invalid() {
        return Ok(false);
    }
    let hwnd: HWND = handle.into();
    // Safety: GetForegroundWindow 没有前置条件，也不会写任何东西。
    Ok(unsafe { GetForegroundWindow() } == hwnd)
}

fn set_value(
    element: &UIElement,
    info: &super::ElementInfo,
    value: &str,
) -> Result<String, ToolFailure> {
    if !info.enabled {
        return Err(ToolFailure::failed(
            "控件现在是禁用状态，设值不会有反应。先处理让它可以用的条件。",
        ));
    }
    let pattern = element.get_pattern::<UIValuePattern>().map_err(|e| {
        ToolFailure::failed(format!(
            "这个控件不能直接设值（没有 Value 模式：{e}）。可以改用 send_keys \
             先聚焦再输入，但那只适合普通输入框；不要对按钮之类的东西发文字。"
        ))
    })?;
    if pattern.is_readonly().unwrap_or(true) {
        return Err(ToolFailure::failed(
            "控件是只读的，设值不会有反应。换一个可编辑的控件，或者用 send_keys。",
        ));
    }
    pattern.set_value(value).map_err(|e| {
        ToolFailure::failed(format!(
            "设值失败了（{e}）。界面可能已经变了，或者这个控件不接受程序化设值。"
        ))
    })?;
    Ok(format!(
        "已给控件设值（{} 字节）。输入框现在显示的就是这份内容。",
        value.len()
    ))
}

fn send_keys_to_control(
    element: &UIElement,
    info: &super::ElementInfo,
    keys: &str,
) -> Result<String, ToolFailure> {
    if !info.enabled {
        return Err(ToolFailure::failed(
            "控件现在是禁用状态，发按键不会有反应。先处理让它可以用的条件。",
        ));
    }
    element.send_keys(keys, 20).map_err(|e| {
        ToolFailure::failed(format!(
            "发按键失败了（{e}）。可能是控件拿不到焦点、按键串语法不对，或者输入法/\
             自绘输入框收不到模拟按键。可以改用 set_value（如果控件支持）。"
        ))
    })?;
    Ok(format!("已向控件发送按键/文字（{} 字节）。", keys.len()))
}

fn send_keys_to_window(window: &UIElement, keys: &str) -> Result<String, ToolFailure> {
    window.send_keys(keys, 20).map_err(|e| {
        ToolFailure::failed(format!(
            "发按键失败了（{e}）。窗口可能拿不到焦点，或者按键串语法不对。\
             如果是要往某个输入框里打字，先用 kivai_ui_controls 找到它，再给 control。"
        ))
    })?;
    Ok(format!("已向窗口发送按键/文字（{} 字节）。", keys.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::confirm::AskKind;
    use crate::deep::paths::Workspace;
    use tokio_util::sync::CancellationToken;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-ui-act-{}",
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

    fn ctx_of(ws: &Workspace) -> ToolCtx<'_> {
        ToolCtx::reading(ws, CancellationToken::new())
    }

    fn click_args() -> Value {
        json!({
            "action": "click",
            "window": "记事本",
            "control": { "name": "保存", "control_type": "Button" }
        })
    }

    #[test]
    fn it_is_execute_and_may_ask() {
        let tool = Act;
        assert_eq!(tool.risk(), Risk::Execute);
        // 「这个工具会不会问」是工具级的；focus_window 那一档由 `gate` 按调用放行。
        assert!(tool.needs_confirmation());
        assert_eq!(tool.name(), "kivai_ui_act");
    }

    /// 点击按**窗口身份**给本轮放行；跨轮永远不给。
    #[tokio::test]
    async fn the_brief_grants_the_window_but_never_remembers() {
        let dir = TempDir::new();
        let ws = Workspace::new(&dir.0).unwrap();
        let ask = Act.ask(&click_args(), &ctx_of(&ws)).expect("参数合法");
        assert_eq!(ask.kind, AskKind::Ui);
        let grant = ask.grant.expect("点击要给「本轮都允许」");
        assert_eq!(grant.key, GrantKey::Scope("ui:记事本|-".into()));
        assert_eq!(grant.label, "本轮都允许操作这个窗口");
        assert!(ask.persist.is_none(), "不许有「总是允许」");
        assert!(ask.existing.is_none());
        assert!(ask.summary.contains("记事本"), "{}", ask.summary);
        assert!(ask.summary.contains("保存"), "{}", ask.summary);
        assert!(ask.preview.contains("控件条件"), "{}", ask.preview);
        assert!(ask.preview.contains("逐字"), "{}", ask.preview);
    }

    /// `focus_window` 根本不经过确认框；换了窗口，key 也跟着换。
    #[tokio::test]
    async fn focus_window_passes_and_another_window_gets_its_own_key() {
        let dir = TempDir::new();
        let ws = Workspace::new(&dir.0).unwrap();
        let focus = json!({ "action": "focus_window", "window": "记事本" });
        assert!(
            matches!(Act.gate(&focus, &ctx_of(&ws)), Ok(Gate::Pass)),
            "focus_window 只是切前台，不该问"
        );

        let click = json!({
            "action": "click",
            "window": "记事本",
            "pid": 4321,
            "control": { "name": "保存" }
        });
        let ask = match Act.gate(&click, &ctx_of(&ws)) {
            Ok(Gate::Ask(ask)) => ask,
            other => panic!("点击必须问：{other:?}"),
        };
        let grant = ask.grant.expect("点击有本轮放行");
        assert_eq!(grant.key, GrantKey::Scope("ui:记事本|4321".into()));
    }

    #[test]
    fn set_value_shows_the_exact_value_in_the_preview() {
        let plan = Act::parse(&json!({
            "action": "set_value",
            "window": "记事本",
            "control": { "automation_id": "edit_box" },
            "value": "第一行\n第二行"
        }))
        .expect("合法");
        let ask = Act::brief_of(&plan);
        assert!(ask.preview.contains("第一行\n第二行"), "{}", ask.preview);
        assert!(ask.preview.contains("整份替换"), "{}", ask.preview);
        assert!(ask.summary.contains("设值"), "{}", ask.summary);
    }

    #[test]
    fn an_empty_value_is_visible_as_clearing_the_field() {
        let plan = Act::parse(&json!({
            "action": "set_value",
            "window": "记事本",
            "control": { "name": "搜索" },
            "value": ""
        }))
        .expect("空值是合法的");
        let ask = Act::brief_of(&plan);
        assert!(ask.preview.contains("空字符串"), "{}", ask.preview);
        assert!(ask.preview.contains("清空"), "{}", ask.preview);
    }

    #[test]
    fn send_keys_shows_the_raw_keys() {
        let plan = Act::parse(&json!({
            "action": "send_keys",
            "window": "记事本",
            "keys": "{ctrl}a{del}你好"
        }))
        .expect("合法");
        let ask = Act::brief_of(&plan);
        assert!(ask.preview.contains("{ctrl}a{del}你好"), "{}", ask.preview);
        assert!(ask.preview.contains("特殊键语法"), "{}", ask.preview);
    }

    #[test]
    fn focus_window_does_not_show_a_control_block() {
        let plan = Act::parse(&json!({
            "action": "focus_window",
            "window": "记事本"
        }))
        .expect("合法");
        let ask = Act::brief_of(&plan);
        assert!(!ask.preview.contains("控件条件"), "{}", ask.preview);
        assert!(ask.summary.contains("前台"), "{}", ask.summary);
        assert!(ask.grant.is_none(), "focus_window 不经过确认框，也就没有放行按钮");
    }

    #[test]
    fn each_action_validates_its_own_fields() {
        let bad = [
            // click 缺 control
            json!({ "action": "click", "window": "记事本" }),
            // set_value 缺 control
            json!({ "action": "set_value", "window": "记事本", "value": "x" }),
            // set_value 缺 value
            json!({ "action": "set_value", "window": "记事本",
                    "control": { "name": "编辑" } }),
            // send_keys 缺 keys
            json!({ "action": "send_keys", "window": "记事本" }),
            // send_keys 空 keys
            json!({ "action": "send_keys", "window": "记事本", "keys": "" }),
            // focus_window 不接受 control
            json!({ "action": "focus_window", "window": "记事本",
                    "control": { "name": "编辑" } }),
            // 混着给 value / keys
            json!({ "action": "click", "window": "记事本",
                    "control": { "name": "编辑" }, "value": "x" }),
            // 控件只给类型，不算身份
            json!({ "action": "click", "window": "记事本",
                    "control": { "control_type": "Button" } }),
            // 未知动作
            json!({ "action": "drag", "window": "记事本" }),
        ];
        for args in bad {
            let e = Act::parse(&args).expect_err(&format!("该失败：{args}"));
            assert!(matches!(e, ToolFailure::Failed(_)), "{args}：{e:?}");
        }
    }

    #[test]
    fn oversized_values_and_keys_are_refused() {
        let value = "a".repeat(limits::VALUE_BYTES + 1);
        let e = Act::parse(&json!({
            "action": "set_value",
            "window": "x",
            "control": { "name": "y" },
            "value": value
        }))
        .expect_err("太长");
        assert!(e.message().contains("太长"), "{}", e.message());

        let keys = "a".repeat(limits::KEYS_BYTES + 1);
        let e = Act::parse(&json!({
            "action": "send_keys",
            "window": "x",
            "keys": keys
        }))
        .expect_err("太长");
        assert!(e.message().contains("太长"), "{}", e.message());
    }

    #[test]
    fn the_schema_has_an_enum_of_the_four_actions() {
        let params = Act.parameters();
        let actions = params["properties"]["action"]["enum"]
            .as_array()
            .expect("enum");
        let names: Vec<_> = actions.iter().filter_map(Value::as_str).collect();
        assert_eq!(
            names,
            vec!["focus_window", "click", "set_value", "send_keys"]
        );
        assert_eq!(params["required"][0], "action");
        assert_eq!(params["required"][1], "window");
    }
}
