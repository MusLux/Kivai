//! `kivai_command_task` —— 后台命令的取结果和停止。
//!
//! 起任务那半边在 [`super::run_command`]（`background: true`）；这个工具只认
//! [`ToolCtx::background_tasks`]，不自己起进程、也不自己解析程序名。
//!
//! `action=output` 是取结果/列任务，`action=stop` 是停掉整棵进程树；合并成一个工具
//! 少一份常驻 schema。
//!
//! ## 为什么取结果只给「新的那一截」
//!
//! 后台任务常常是开发服务器：同一屏日志没必要发第二遍。每次取结果都会推进
//! 游标，所以模型看到的是「上次之后又发生了什么」——它要的判断（编译过了没有、
//! 服务器起来没有）几乎全在最新那几行里。
//!
//! ## 为什么没有单独的 `kivai_command_list`
//!
//! `action=output` 不带 `id` 就是列表。少一个工具就少一份 schema，而
//! 「看输出」和「看有哪些任务」本来就是同一个动作的两步。

use super::{
    Risk, Tool, ToolCtx, ToolLimits, arg_str_opt, arg_usize_opt, human_size, limits,
};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use crate::tools::background::{
    BackgroundInfo, BackgroundSnapshot, BackgroundState, BackgroundTasks,
};
use crate::tools::console_text::Decode;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub struct CommandTask;

impl CommandTask {
    fn tasks<'a>(ctx: &ToolCtx<'a>) -> Result<&'a dyn BackgroundTasks, ToolFailure> {
        ctx.background_tasks.ok_or_else(|| {
            ToolFailure::denied(
                "这个环境没有后台命令登记处，所以看不了后台任务。\
                 后台命令只在深度AI 的主对话里能用。",
            )
        })
    }

    /// 等它结束（或者等满 `wait_ms`），然后取一次快照。
    async fn wait_and_snapshot(
        tasks: &dyn BackgroundTasks,
        id: &str,
        wait: Duration,
        ctx: &ToolCtx<'_>,
    ) -> Result<BackgroundSnapshot, ToolFailure> {
        let deadline = Instant::now() + wait.min(limits::BACKGROUND_WAIT_MAX);
        loop {
            let done = tasks
                .list()
                .into_iter()
                .find(|t| t.id == id)
                .map(|t| t.state != BackgroundState::Running)
                .unwrap_or(true);
            if done || ctx.cancel.is_cancelled() || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tasks.snapshot(id).await
    }
}

fn action_of(args: &Value) -> Result<String, ToolFailure> {
    let action = arg_str_opt(args, "action")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "output".to_string());
    match action.as_str() {
        "output" | "stop" => Ok(action),
        other => Err(ToolFailure::failed(format!(
            "action 只能是 output（取输出/列任务）或 stop（停任务），收到「{other}」。"
        ))),
    }
}

#[async_trait::async_trait]
impl Tool for CommandTask {
    fn name(&self) -> &str {
        "kivai_command_task"
    }

    fn description(&self) -> &str {
        "后台命令：action=output（默认）给 id 返回**上次之后新出现**的 stdout/stderr、\
         状态和退出码（wait_ms 最多等 60000 毫秒），不给 id 就列出全部任务；\
         action=stop 停掉 id 的整棵进程树（已经结束的回一句现状，不算失败）。\
         后台命令用 kivai_run_command 加 background=true 起，最多跑 30 分钟；\
         输出超上限会挤掉最旧的并写明丢了多少。还在跑可以再取；停自己起的任务不需要确认。\
         ⚠️ stdout 空不代表没出错——报错在 stderr 上。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["output", "stop"],
                    "description": "output（默认）取输出或列任务；stop 停掉任务。"
                },
                "id": {
                    "type": "string",
                    "description": "后台任务 id（bg-N）；action=output 不填就列出全部任务，action=stop 必填。"
                },
                "wait_ms": {
                    "type": "integer",
                    "description": "action=output 时最多等多少毫秒再取，默认 0，上限 60000。"
                }
            }
        })
    }

    fn risk(&self) -> Risk {
        Risk::Execute
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let action = action_of(args)?;
        let id = arg_str_opt(args, "id")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if action == "stop" {
            let Some(id) = id else {
                return Err(ToolFailure::failed(
                    "action=stop 要给 id（bg-N）；不确定就先不带 id 调一次 action=output 看列表。",
                ));
            };
            let tasks = Self::tasks(ctx)?;
            return tasks.stop(&id).await;
        }

        let tasks = Self::tasks(ctx)?;
        let wait = arg_usize_opt(args, "wait_ms")
            .map(|ms| {
                Duration::from_millis(
                    ms.min(limits::BACKGROUND_WAIT_MAX.as_millis() as usize) as u64,
                )
            })
            .unwrap_or(Duration::ZERO);

        let Some(id) = id else {
            return Ok(list_text(&tasks.list()));
        };

        let snap = Self::wait_and_snapshot(tasks, &id, wait, ctx).await?;
        Ok(snapshot_text(&snap))
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            max_output_bytes: Some(limits::CMD_OUTPUT_BYTES.saturating_mul(2)),
            timeout: Some(limits::BACKGROUND_WAIT_MAX),
            max_timeout: Some(limits::BACKGROUND_WAIT_MAX),
            ..ToolLimits::default()
        }
    }
}

fn state_label(state: BackgroundState, exit_code: Option<i32>) -> String {
    match state {
        BackgroundState::Running => "还在跑".to_string(),
        BackgroundState::Exited => match exit_code {
            Some(0) => "已经结束：退出码 0（成功）".to_string(),
            Some(c) => format!("已经结束：退出码 {c}（失败）"),
            None => "已经结束：没有退出码（被强行结束）".to_string(),
        },
        BackgroundState::TimedOut => "已经到 30 分钟上限，被我杀掉了".to_string(),
        BackgroundState::Stopped => "已经被停掉".to_string(),
        BackgroundState::Lost => "没能等到它结束（句柄出错了）".to_string(),
    }
}

fn secs(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64())
}

fn list_text(items: &[BackgroundInfo]) -> String {
    if items.is_empty() {
        return "现在没有后台命令。要用的话，用 kivai_run_command 并加 \"background\": true。\n"
            .to_string();
    }
    let mut s = format!("后台命令 {} 条（新的在前）：\n", items.len());
    for t in items {
        s.push_str(&format!(
            "- {}  [{}]  {} 秒  {}\n",
            t.id,
            state_label(t.state, t.exit_code),
            secs(t.elapsed),
            t.label
        ));
    }
    s.push_str(
        "\n要看某个任务的输出，用 kivai_command_task（action=output）并带上这个 id；\
         要停它用 action=stop。\n",
    );
    s
}

fn snapshot_text(s: &BackgroundSnapshot) -> String {
    let mut out = String::new();
    out.push_str(&format!("后台任务：{}（{}）\n", s.id, s.label));
    out.push_str(&format!("程序：{}\n", s.program));
    out.push_str(&format!("工作目录：{}\n", display(&s.cwd)));
    out.push_str(&format!("状态：{}\n", state_label(s.state, s.exit_code)));
    out.push_str(&format!("用时：{} 秒\n", secs(s.elapsed)));

    if s.skipped_bytes > 0 {
        out.push_str(&format!(
            "\n⚠️ 你开始读之前已经有 {} 的输出被挤掉了（只保留最近那一段）。\n",
            human_size(s.skipped_bytes)
        ));
    }

    push_stream(&mut out, "stdout", "普通输出", &s.stdout);
    push_stream(&mut out, "stderr", "报错和警告", &s.stderr);

    // 这一段只解释「字节是怎么解出来的」，**不判断命令成败**：同一份快照后面
    // 可能紧跟着「这一条是失败的」，说「命令本身没出错」会自相矛盾。
    match s.decode {
        Decode::Utf8 => {}
        Decode::Gbk => out.push_str(
            "\n（这段不是 UTF-8，已按 GBK/GB18030 解码——中文 Windows 的程序常这样\
             写输出。这只是编码选择，不代表命令成功还是失败；成没成看上面的状态和\
             退出码。）\n",
        ),
        Decode::Lossy => out.push_str(
            "\n（⚠️ 这段里有既不是合法 UTF-8、也不是合法 GBK/GB18030 的字节，已经用 \
             � 替换掉了——多半是真的二进制输出，或者用了别的编码。这只是编码问题，\
             不代表命令成功还是失败。）\n",
        ),
    }

    if matches!(s.state, BackgroundState::Running) {
        out.push_str(
            "\n它还在跑。过一会儿再用 kivai_command_task（action=output）取新输出；\
             要停就用 action=stop。不要直接重跑同一条命令——那会变成两个实例。\n",
        );
    }

    if matches!(s.state, BackgroundState::Exited) && s.exit_code != Some(0) {
        out.push_str(
            "\n它已经以非零退出码结束——这一条是失败的。下面这段输出就是失败原因。\n",
        );
    }

    out
}

fn push_stream(out: &mut String, name: &str, what: &str, text: &str) {
    if text.is_empty() {
        // 新输出为空是**正常**的：任务还没写东西，或者上次已经取过了。
        // 说一句，免得模型把「空」当成「工具坏了」。
        return;
    }
    let mut clipped = text;
    let mut cut = 0usize;
    if text.len() > limits::CMD_OUTPUT_BYTES {
        // 留尾巴：报错在最后，和前台那条同一个理由。
        let mut start = text.len() - limits::CMD_OUTPUT_BYTES;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        clipped = &text[start..];
        cut = start;
    }
    out.push_str(&format!("\n── {name}（{what}）──\n"));
    if cut > 0 {
        out.push_str(&format!(
            "……（开头有 {} 没给你看，只留了最后那一截）……\n",
            human_size(cut as u64)
        ));
    }
    out.push_str(clipped);
    if !clipped.ends_with('\n') {
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;
    use crate::tools::background::BackgroundSnapshot;
    use std::path::PathBuf;

    fn snap(state: BackgroundState, code: Option<i32>, stdout: &str, stderr: &str) -> BackgroundSnapshot {
        BackgroundSnapshot {
            id: "bg-1".into(),
            label: "cargo test".into(),
            program: "cargo".into(),
            cwd: PathBuf::from(r"C:\work"),
            state,
            exit_code: code,
            elapsed: Duration::from_millis(1500),
            stdout: stdout.into(),
            stderr: stderr.into(),
            skipped_bytes: 0,
            decode: Decode::Utf8,
        }
    }

    #[test]
    fn a_finished_task_says_its_exit_code_and_output() {
        let text = snapshot_text(&snap(
            BackgroundState::Exited,
            Some(0),
            "test result: ok. 12 passed",
            "",
        ));
        assert!(text.contains("退出码 0"), "{text}");
        assert!(text.contains("test result"), "{text}");
        assert!(!text.contains("还在跑"), "结束了就不该说还在跑：{text}");
    }

    #[test]
    fn a_failed_task_makes_the_failure_explicit() {
        let text = snapshot_text(&snap(
            BackgroundState::Exited,
            Some(101),
            "",
            "error[E0001]: bad",
        ));
        assert!(text.contains("退出码 101"), "{text}");
        assert!(text.contains("失败"), "{text}");
        assert!(text.contains("非零退出码"), "{text}");
        assert!(text.contains("error[E0001]"), "{text}");
    }

    /// 2026-12-05 实测的坑：GBK 提示写着「命令本身没出错」，同一条结果后面又写
    /// 「这一条是失败的」——模型不知道该信哪句。编码说明只谈编码，不判断成败。
    #[test]
    fn a_gbk_note_does_not_claim_the_command_succeeded() {
        let mut s = snap(
            BackgroundState::Exited,
            Some(1),
            "信息",
            "错误",
        );
        s.decode = Decode::Gbk;
        let text = snapshot_text(&s);
        assert!(text.contains("GBK/GB18030"), "{text}");
        assert!(
            !text.contains("命令本身没出错"),
            "编码说明不许替命令的成败下结论：{text}"
        );
        assert!(text.contains("这一条是失败的"), "{text}");
    }

    #[test]
    fn a_running_task_tells_the_model_not_to_rerun_it() {
        let text = snapshot_text(&snap(BackgroundState::Running, None, "listening on 3000", ""));
        assert!(text.contains("还在跑"), "{text}");
        assert!(text.contains("不要直接重跑"), "{text}");
    }

    #[test]
    fn merged_tool_keeps_the_stop_floor_and_never_asks() {
        // 合并后它带着 stop 这个动作，所以整件工具按「默认权限」起、风险是执行；
        // 但停的是模型自己起的任务，不弹确认框。
        assert_eq!(CommandTask.required_mode(), PermissionMode::Default);
        assert_eq!(CommandTask.risk(), Risk::Execute);
        assert!(!CommandTask.needs_confirmation());
    }

    #[test]
    fn action_defaults_to_output_and_rejects_unknown_values() {
        assert_eq!(action_of(&json!({})).unwrap(), "output");
        assert_eq!(action_of(&json!({ "action": "output" })).unwrap(), "output");
        assert_eq!(action_of(&json!({ "action": "stop" })).unwrap(), "stop");
        let e = action_of(&json!({ "action": "kill" })).unwrap_err();
        assert!(e.message().contains("kill"), "{}", e.message());
    }

    #[test]
    fn the_list_shows_ids_and_says_how_to_use_them() {
        let items = vec![BackgroundInfo {
            id: "bg-2".into(),
            label: "npm run dev".into(),
            state: BackgroundState::Running,
            exit_code: None,
            elapsed: Duration::from_secs(2),
        }];
        let text = list_text(&items);
        assert!(text.contains("bg-2"), "{text}");
        assert!(text.contains("kivai_command_task"), "{text}");
        assert!(text.contains("action=output"), "{text}");
        assert!(text.contains("action=stop"), "{text}");
        assert!(list_text(&[]).contains("background"), "空列表要指路怎么起任务");
    }
}

/// 后台命令工具也是常驻的；压短后用预算钉住。
#[cfg(test)]
mod budget {
    use super::*;

    #[test]
    fn the_schema_stays_within_budget() {
        let spec = CommandTask.spec();
        let desc = spec.description.chars().count();
        assert!(
            desc <= 280,
            "{} 说明长到 {desc} 字：{}",
            spec.name,
            spec.description
        );
        let params = serde_json::to_string(&spec.parameters).unwrap();
        let chars = params.chars().count();
        assert!(
            chars <= 360,
            "{} 参数 schema 长到 {chars} 字：{params}",
            spec.name
        );
    }

    /// 增量输出、stderr 警告、停止对象——这几条不能压没。
    #[test]
    fn the_description_keeps_its_key_contracts() {
        for word in [
            "上次之后新出现",
            "stdout",
            "stderr",
            "30 分钟",
            "action=stop",
            "整棵进程树",
            "background=true",
            "不需要确认",
        ] {
            assert!(
                CommandTask.description().contains(word),
                "kivai_command_task 说明丢了「{word}」：{}",
                CommandTask.description()
            );
        }
    }
}
