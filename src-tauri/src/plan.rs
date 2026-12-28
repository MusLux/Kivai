//! 规划模块：一份属于**会话**的执行计划。
//!
//! ## 它是什么
//!
//! 用户提一个复杂需求时，主模型先用 `kivai_plan` 把需求拆成可执行的步骤，
//! 每一步都写清「怎么算做完」（`done_when`）。之后每一轮请求的末尾都会带上
//! 这份计划的**当前状态**——不是靠模型记得，而是结构上每轮都重新告诉它。
//!
//! 计划**不扩权**：它不能扩大工具范围、不能绕过确认、不能自动放行任何东西。
//! 它只是一份被反复注入的执行依据，真正动手的仍然是普通的工具调用。
//!
//! ## 为什么整份写、不搞增量命令
//!
//! 弱模型最容易错的地方是「状态转换」：`start` / `finish` / `block` 这类命令
//! 要求它记住当前步骤 id，而它经常记错或重复调用。整份文档写回只需要它把
//! 「现在的事实」说一遍，校验在 Rust 这边做（唯一一个 in_progress、最多一个
//! blocked、完成标准必填……），错了就整份拒绝并告诉它哪里不对。
//!
//! ## 新旧任务
//!
//! 一个会话最多一份计划（`plans.session_id` 是主键）。用户换了新任务时，模型
//! 整份覆盖，不留历史——第一期的口径是「当前这件事的计划」，不是任务簿。

use crate::db::now_ms;
use crate::error::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// 最多几步。超过就不是「拆解」，是把清单抄了一遍。
pub const MAX_STEPS: usize = 20;
/// 最多几条原始需求。需求是拿来对照验收的，不是正文。
pub const MAX_REQUIREMENTS: usize = 10;
pub const MAX_REQUIREMENT_CHARS: usize = 80;
pub const MAX_GOAL_CHARS: usize = 200;
pub const MAX_STEP_ID_CHARS: usize = 32;
pub const MAX_STEP_TITLE_CHARS: usize = 80;
pub const MAX_DONE_WHEN_CHARS: usize = 200;
pub const MAX_NOTE_CHARS: usize = 160;
pub const MAX_DECISIONS: usize = 12;
pub const MAX_ASSUMPTIONS: usize = 12;
pub const MAX_CONTEXT_CHARS: usize = 160;
pub const MAX_QUESTION_CHARS: usize = 200;
pub const MAX_OPTION_CHARS: usize = 80;
pub const MAX_BLOCKED_OPTIONS: usize = 4;
pub const MAX_CHECKED_ITEMS: usize = 6;
/// 注入计划块的目标/硬上限（字符数）。超过目标先压缩，超过硬上限再截。
pub const INJECT_TARGET_CHARS: usize = 1200;
pub const INJECT_HARD_CHARS: usize = 2000;

/// 一步的状态。`blocked` 表示「停下来等用户回答」，不是「做失败了」。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Blocked,
    Done,
    Skipped,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pending => "pending",
            StepStatus::InProgress => "in_progress",
            StepStatus::Blocked => "blocked",
            StepStatus::Done => "done",
            StepStatus::Skipped => "skipped",
        }
    }

    fn is_finished(self) -> bool {
        matches!(self, StepStatus::Done | StepStatus::Skipped)
    }

    fn marker(self) -> &'static str {
        match self {
            StepStatus::Pending => " ",
            StepStatus::InProgress => "~",
            StepStatus::Blocked => "!",
            StepStatus::Done => "x",
            StepStatus::Skipped => "-",
        }
    }
}

/// 一个步骤。`done_when` 必填——没有完成标准的步骤，模型自己也没法判断
/// 「这一步算不算完了」，于是最常见的结果就是提前说完成。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PlanStep {
    pub id: String,
    pub title: String,
    /// 可判定的完成标准。写「跑 `npm test` 全绿」，不要写「完成登录功能」。
    pub done_when: String,
    #[serde(default = "default_status")]
    pub status: StepStatus,
    #[serde(default)]
    pub note: Option<String>,
    /// 这一步对应原始需求里的第几条（0 起的下标）。用于验收覆盖检查。
    #[serde(default)]
    pub covers: Vec<usize>,
    /// 只有 `status == blocked` 时才该有。里面必须带「已经查过什么」。
    #[serde(default)]
    pub blocked: Option<BlockedQuestion>,
}

fn default_status() -> StepStatus {
    StepStatus::Pending
}

/// 一次「必须打断用户」的问题。
///
/// `checked` 不是装饰：模型在问之前要先做最小调查，并把查过什么写出来。
/// 用户看到「我已经查了 A/B，两处结论冲突，选哪个」会觉得被尊重；看到
/// 「请告诉我怎么做」只会觉得这钱白花了。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BlockedQuestion {
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub checked: Vec<String>,
}

/// 一份完整计划。工具每次写回的都是这个形状。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PlanDocument {
    pub goal: String,
    #[serde(default)]
    pub requirements: Vec<String>,
    #[serde(default)]
    pub steps: Vec<PlanStep>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub assumptions: Vec<String>,
}

impl PlanDocument {
    /// 全量校验。一次把**所有**问题都列出来：弱模型改一处再来一次的话，
/// 一份 20 步的计划能来回折腾十几轮。
    pub fn validate(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();

        let goal = self.goal.trim();
        if goal.is_empty() {
            errors.push("goal 不能为空：用一句话写清这次要交付什么。".to_string());
        } else if chars(goal) > MAX_GOAL_CHARS {
            errors.push(format!(
                "goal 有 {} 个字，最多 {MAX_GOAL_CHARS} 个。",
                chars(goal)
            ));
        }

        if self.requirements.len() > MAX_REQUIREMENTS {
            errors.push(format!(
                "requirements 有 {} 条，最多 {MAX_REQUIREMENTS} 条。只留真正要逐条验收的。",
                self.requirements.len()
            ));
        }
        for (i, r) in self.requirements.iter().enumerate() {
            let r = r.trim();
            if r.is_empty() {
                errors.push(format!("requirements[{}] 是空字符串。", i));
            } else if chars(r) > MAX_REQUIREMENT_CHARS {
                errors.push(format!(
                    "requirements[{}] 有 {} 个字，最多 {MAX_REQUIREMENT_CHARS} 个。",
                    i,
                    chars(r)
                ));
            }
        }

        if self.steps.is_empty() {
            errors.push("steps 不能为空：至少要有一步。".to_string());
        } else if self.steps.len() > MAX_STEPS {
            errors.push(format!(
                "steps 有 {} 步，最多 {MAX_STEPS} 步。超过就先合并相近的步骤。",
                self.steps.len()
            ));
        }

        let mut ids = std::collections::HashSet::new();
        let mut in_progress = Vec::new();
        let mut blocked = Vec::new();
        for (i, step) in self.steps.iter().enumerate() {
            let at = format!("steps[{i}]");
            let id = step.id.trim();
            if id.is_empty() {
                errors.push(format!("{at}.id 不能为空（给一个稳定的短 id）。"));
            } else if id.len() > MAX_STEP_ID_CHARS
                || !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                errors.push(format!(
                    "{at}.id 只能用字母、数字、下划线或连字符，最多 {MAX_STEP_ID_CHARS} 个字符。"
                ));
            } else if !ids.insert(id.to_string()) {
                errors.push(format!("{at}.id「{id}」重复了。每一步的 id 必须唯一。"));
            }

            let title = step.title.trim();
            if title.is_empty() {
                errors.push(format!("{at}.title 不能为空。"));
            } else if chars(title) > MAX_STEP_TITLE_CHARS {
                errors.push(format!(
                    "{at}.title 有 {} 个字，最多 {MAX_STEP_TITLE_CHARS} 个。",
                    chars(title)
                ));
            }

            let done_when = step.done_when.trim();
            if done_when.is_empty() {
                errors.push(format!(
                    "{at}.done_when 不能为空：写清这一步怎么算做完（越可判定越好）。"
                ));
            } else if chars(done_when) > MAX_DONE_WHEN_CHARS {
                errors.push(format!(
                    "{at}.done_when 有 {} 个字，最多 {MAX_DONE_WHEN_CHARS} 个。",
                    chars(done_when)
                ));
            }

            if let Some(note) = &step.note
                && chars(note.trim()) > MAX_NOTE_CHARS
            {
                errors.push(format!("{at}.note 最多 {MAX_NOTE_CHARS} 个字。"));
            }
            if step.status == StepStatus::Skipped
                && step
                    .note
                    .as_deref()
                    .map(|n| n.trim().is_empty())
                    .unwrap_or(true)
            {
                errors.push(format!(
                    "{at}.status 是 skipped，但没写 note：写清为什么跳过这一步。"
                ));
            }

            match step.status {
                StepStatus::InProgress => in_progress.push(i),
                StepStatus::Blocked => blocked.push(i),
                _ => {}
            }

            if step.status == StepStatus::Blocked {
                let Some(q) = &step.blocked else {
                    errors.push(format!(
                        "{at}.status 是 blocked，但没写 blocked.question。\
                         要通过对话问用户时，把问题和已查过的东西都写上。"
                    ));
                    continue;
                };
                let question = q.question.trim();
                if question.is_empty() {
                    errors.push(format!("{at}.blocked.question 不能为空。"));
                } else if chars(question) > MAX_QUESTION_CHARS {
                    errors.push(format!(
                        "{at}.blocked.question 最多 {MAX_QUESTION_CHARS} 个字。"
                    ));
                }
                if q.options.len() > MAX_BLOCKED_OPTIONS {
                    errors.push(format!(
                        "{at}.blocked.options 最多 {MAX_BLOCKED_OPTIONS} 个。"
                    ));
                }
                for (j, o) in q.options.iter().enumerate() {
                    if o.trim().is_empty() {
                        errors.push(format!("{at}.blocked.options[{j}] 是空的。"));
                    } else if chars(o.trim()) > MAX_OPTION_CHARS {
                        errors.push(format!(
                            "{at}.blocked.options[{j}] 最多 {MAX_OPTION_CHARS} 个字。"
                        ));
                    }
                }
                if q.checked.is_empty() {
                    errors.push(format!(
                        "{at}.blocked.checked 不能为空：写清问之前已经查过什么。\
                         一条都没查的话，先做最小调查再决定要不要问。"
                    ));
                }
                if q.checked.len() > MAX_CHECKED_ITEMS {
                    errors.push(format!(
                        "{at}.blocked.checked 最多 {MAX_CHECKED_ITEMS} 条。"
                    ));
                }
                for (j, c) in q.checked.iter().enumerate() {
                    if c.trim().is_empty() {
                        errors.push(format!("{at}.blocked.checked[{j}] 是空的。"));
                    } else if chars(c.trim()) > MAX_OPTION_CHARS {
                        errors.push(format!(
                            "{at}.blocked.checked[{j}] 最多 {MAX_OPTION_CHARS} 个字。"
                        ));
                    }
                }
            } else if step.blocked.is_some() {
                errors.push(format!(
                    "{at} 带了 blocked，但 status 不是 blocked。\
                     不再需要回答时把 blocked 去掉；要等用户回答就把 status 改成 blocked。"
                ));
            }

            for r in &step.covers {
                if *r >= self.requirements.len() {
                    errors.push(format!(
                        "{at}.covers 里有 {r}，但 requirements 只有 {} 条（下标从 0 开始）。",
                        self.requirements.len()
                    ));
                }
            }
        }

        if in_progress.len() > 1 {
            errors.push(format!(
                "同时有 {} 步是 in_progress，只能有一步。\
                 正在做哪一步就标哪一步，别的保持 pending。",
                in_progress.len()
            ));
        }
        if blocked.len() > 1 {
            errors.push(format!(
                "同时有 {} 步是 blocked，一次只能问用户一件事。\
                 把不相关的问题并进同一步的 blocked.question 里。",
                blocked.len()
            ));
        }
        if !blocked.is_empty() && !in_progress.is_empty() {
            errors.push(
                "有步骤在等用户回答（blocked）时，不能再有 in_progress 的步骤——\
                 这一轮应该停下来问，而不是继续做别的。"
                    .to_string(),
            );
        }

        if self.decisions.len() > MAX_DECISIONS {
            errors.push(format!("decisions 最多 {MAX_DECISIONS} 条。"));
        }
        for (i, d) in self.decisions.iter().enumerate() {
            if chars(d.trim()) > MAX_CONTEXT_CHARS {
                errors.push(format!(
                    "decisions[{i}] 最多 {MAX_CONTEXT_CHARS} 个字。"
                ));
            }
        }
        if self.assumptions.len() > MAX_ASSUMPTIONS {
            errors.push(format!("assumptions 最多 {MAX_ASSUMPTIONS} 条。"));
        }
        for (i, a) in self.assumptions.iter().enumerate() {
            if chars(a.trim()) > MAX_CONTEXT_CHARS {
                errors.push(format!(
                    "assumptions[{i}] 最多 {MAX_CONTEXT_CHARS} 个字。"
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    pub fn done_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count()
    }

    pub fn skipped_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.status == StepStatus::Skipped)
            .count()
    }

    pub fn finished_steps(&self) -> usize {
        self.steps.iter().filter(|s| s.status.is_finished()).count()
    }

    pub fn finished(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|s| s.status.is_finished())
    }

    /// 现在眼睛该看的那一步：优先 in_progress，其次 blocked（在等用户），
    /// 否则第一个 pending。
    pub fn current_index(&self) -> Option<usize> {
        for wanted in [
            StepStatus::InProgress,
            StepStatus::Blocked,
            StepStatus::Pending,
        ] {
            if let Some(i) = self.steps.iter().position(|s| s.status == wanted) {
                return Some(i);
            }
        }
        None
    }

    pub fn blocked_step(&self) -> Option<&PlanStep> {
        self.steps
            .iter()
            .find(|s| s.status == StepStatus::Blocked)
    }

    /// 注入块的标题行。完成数按 `done + skipped` 算，跳过数单独说清楚，
    /// 免得界面/回执上的进度和实际落定数对不上。
    fn context_header(&self, current: Option<usize>) -> String {
        let total = self.steps.len();
        let done = self.done_steps();
        let skipped = self.skipped_steps();
        let finished = done + skipped;
        let mut h = format!("## 当前计划（{finished}/{total} 步已落定");
        if skipped > 0 {
            h.push_str(&format!("：完成 {done}、跳过 {skipped}"));
        }
        if let Some(i) = current {
            h.push_str(&format!("，第 {}/{} 步", i + 1, total));
        }
        h.push_str("）\n");
        h
    }

    /// 给注入那段用的渲染。
    ///
    /// 目标 1200 字、硬上限 2000 字。超过目标后按字段优先级分档缩短，**绝不整段
    /// 从末尾硬截**：当前步骤的 `done_when`、blocked 的 question/options/checked、
    /// 原始需求、已定决策、步骤列表和执行规则每一档都保留，只缩短单条长度。
    pub fn render_for_context(&self) -> String {
        let current = self.current_index();
        let mut s = self.context_header(current);

        s.push_str(&format!("目标：{}\n", truncate(self.goal.trim(), 160)));

        if !self.requirements.is_empty() {
            s.push_str("原始需求：");
            for (i, r) in self.requirements.iter().enumerate() {
                if i > 0 {
                    s.push('；');
                }
                s.push_str(&format!("R{} {}", i + 1, truncate(r.trim(), 60)));
            }
            s.push('\n');
        }

        s.push_str("步骤：\n");
        for (i, step) in self.steps.iter().enumerate() {
            let active = current == Some(i);
            if step.status.is_finished() {
                s.push_str(&format!(
                    "{}. [{}] {} {}\n",
                    i + 1,
                    step.status.marker(),
                    step.id,
                    truncate(step.title.trim(), 50)
                ));
            } else if active {
                s.push_str(&format!(
                    "{}. [{}] {} {} —— 完成标准：{}\n",
                    i + 1,
                    step.status.marker(),
                    step.id,
                    truncate(step.title.trim(), 60),
                    truncate(step.done_when.trim(), 140)
                ));
            } else {
                s.push_str(&format!(
                    "{}. [{}] {} {}\n",
                    i + 1,
                    step.status.marker(),
                    step.id,
                    truncate(step.title.trim(), 60)
                ));
            }
        }

        if let Some(step) = self.blocked_step()
            && let Some(q) = &step.blocked
        {
            s.push_str("停在这里等用户回答：");
            s.push_str(&truncate(q.question.trim(), 160));
            if !q.options.is_empty() {
                s.push_str("（可选：");
                s.push_str(
                    &q.options
                        .iter()
                        .enumerate()
                        .map(|(i, o)| format!("{}. {}", i + 1, truncate(o.trim(), 60)))
                        .collect::<Vec<_>>()
                        .join(" / "),
                );
                s.push('）');
            }
            s.push('\n');
            if !q.checked.is_empty() {
                s.push_str("已查：");
                s.push_str(
                    &q
                        .checked
                        .iter()
                        .map(|c| truncate(c.trim(), 60))
                        .collect::<Vec<_>>()
                        .join("；"),
                );
                s.push('\n');
            }
        }

        // 用户答过的事**一条都不能丢**：丢了模型就会重问，而重问已定的事
        // 比不问更消耗人（用户 2026-11-18 定的协议）。超预算时由下面的分档
        // 渲染统一缩短单条，但条数和条目本身都保留。
        if !self.decisions.is_empty() {
            s.push_str("已定：");
            s.push_str(
                &self
                    .decisions
                    .iter()
                    .map(|d| truncate(d.trim(), 60))
                    .collect::<Vec<_>>()
                    .join("；"),
            );
            s.push('\n');
        }
        if !self.assumptions.is_empty() {
            s.push_str("假设：");
            s.push_str(
                &self
                    .assumptions
                    .iter()
                    .map(|a| truncate(a.trim(), 60))
                    .collect::<Vec<_>>()
                    .join("；"),
            );
            s.push('\n');
        }

        s.push_str(
            "执行规则：每完成一步就立刻用 `kivai_plan` 写回整份计划并更新状态；\
             `done_when` 没达到不能标 done；有 blocked 时先停下来问用户。\n",
        );

        if chars(&s) <= INJECT_TARGET_CHARS {
            return s;
        }

        // 超目标：分档压缩。每一档都保留所有受保护字段，只把每条缩短；
        // 最后返回最先落进硬上限的那一档。最紧一档按校验上限算也放得下。
        const TIERS: [ContextCaps; 3] = [
            ContextCaps {
                goal: 120,
                requirement: 30,
                decision: 45,
                assumption: 24,
                step_title: 36,
                current_done_when: 140,
                question: 140,
                option: 32,
                checked: 30,
            },
            ContextCaps {
                goal: 80,
                requirement: 18,
                decision: 28,
                assumption: 14,
                step_title: 20,
                current_done_when: 90,
                question: 90,
                option: 20,
                checked: 18,
            },
            ContextCaps {
                goal: 50,
                requirement: 10,
                decision: 14,
                assumption: 8,
                step_title: 10,
                current_done_when: 55,
                question: 50,
                option: 12,
                checked: 10,
            },
        ];
        let mut last = String::new();
        for caps in &TIERS {
            last = self.render_compact(caps);
            if chars(&last) <= INJECT_HARD_CHARS {
                return last;
            }
        }
        // 合法计划最紧一档一定在硬上限内；旧库里万一有超限数据，也不从
        // 末尾硬截，而是用更紧的单条上限再渲染一次。
        let tight = ContextCaps {
            goal: 20,
            requirement: 6,
            decision: 8,
            assumption: 2,
            step_title: 4,
            current_done_when: 24,
            question: 20,
            option: 6,
            checked: 6,
        };
        let fallback = self.render_compact(&tight);
        if chars(&fallback) < chars(&last) {
            fallback
        } else {
            last
        }
    }

    fn render_compact(&self, caps: &ContextCaps) -> String {
        let current = self.current_index();
        let mut compact = self.context_header(current);
        compact.push_str(&format!(
            "目标：{}\n",
            truncate(self.goal.trim(), caps.goal)
        ));
        if !self.requirements.is_empty() {
            compact.push_str("需求：");
            for (i, r) in self.requirements.iter().enumerate() {
                if i > 0 {
                    compact.push('；');
                }
                compact.push_str(&format!(
                    "R{} {}",
                    i + 1,
                    truncate(r.trim(), caps.requirement)
                ));
            }
            compact.push('\n');
        }
        if !self.decisions.is_empty() {
            compact.push_str("已定：");
            compact.push_str(
                &self
                    .decisions
                    .iter()
                    .map(|d| truncate(d.trim(), caps.decision))
                    .collect::<Vec<_>>()
                    .join("；"),
            );
            compact.push('\n');
        }
        if !self.assumptions.is_empty() {
            compact.push_str("假设：");
            compact.push_str(
                &self
                    .assumptions
                    .iter()
                    .map(|a| truncate(a.trim(), caps.assumption))
                    .collect::<Vec<_>>()
                    .join("；"),
            );
            compact.push('\n');
        }
        compact.push_str("步骤：");
        for (i, step) in self.steps.iter().enumerate() {
            compact.push_str(&format!(
                " {}.{}[{}]{}",
                i + 1,
                step.id,
                step.status.marker(),
                truncate(step.title.trim(), caps.step_title)
            ));
            if current == Some(i) {
                compact.push_str(&format!(
                    "（完成标准：{}）",
                    truncate(step.done_when.trim(), caps.current_done_when)
                ));
            }
        }
        compact.push('\n');

        if let Some(step) = self.blocked_step()
            && let Some(q) = &step.blocked
        {
            compact.push_str(&format!(
                "等用户回答：{}",
                truncate(q.question.trim(), caps.question)
            ));
            if !q.options.is_empty() {
                compact.push_str("（可选：");
                compact.push_str(
                    &q.options
                        .iter()
                        .enumerate()
                        .map(|(i, o)| format!("{}. {}", i + 1, truncate(o.trim(), caps.option)))
                        .collect::<Vec<_>>()
                        .join(" / "),
                );
                compact.push('）');
            }
            compact.push('\n');
            if !q.checked.is_empty() {
                compact.push_str(&format!(
                    "已查：{}\n",
                    q.checked
                        .iter()
                        .map(|c| truncate(c.trim(), caps.checked))
                        .collect::<Vec<_>>()
                        .join("；")
                ));
            }
        }
        compact.push_str(
            "规则：完成一步用 `kivai_plan` 更新；done_when 未达标不能 done。\n",
        );
        compact
    }

    /// 收尾核对用：列出所有没落定的步骤。`None` = 没有计划或计划已经全部落定。
    pub fn finish_check(&self) -> Option<FinishCheck> {
        if self.finished() {
            return None;
        }
        let unfinished: Vec<UnfinishedStep> = self
            .steps
            .iter()
            .filter(|s| !s.status.is_finished())
            .map(|s| UnfinishedStep {
                id: s.id.clone(),
                title: s.title.clone(),
                status: s.status,
            })
            .collect();
        let blocked = self.blocked_step().map(|s| {
            s.blocked
                .as_ref()
                .map(|q| q.question.clone())
                .unwrap_or_else(|| s.title.clone())
        });
        // covers 只是提醒：只有计划里确实用了 covers 才核对，没用的老计划不打扰。
        // 被跳过的步骤不算覆盖，其余未落定步骤仍算「有人负责」。
        let mut uncovered = Vec::new();
        if self.steps.iter().any(|s| !s.covers.is_empty()) {
            for (i, _) in self.requirements.iter().enumerate() {
                let covered = self.steps.iter().any(|s| {
                    s.status != StepStatus::Skipped && s.covers.contains(&i)
                });
                if !covered {
                    uncovered.push(i + 1);
                }
            }
        }
        Some(FinishCheck {
            goal: self.goal.clone(),
            requirements: self.requirements.clone(),
            unfinished,
            blocked,
            uncovered,
        })
    }
}

/// 压缩渲染每一档的单条字段长度上限。
struct ContextCaps {
    goal: usize,
    requirement: usize,
    decision: usize,
    assumption: usize,
    step_title: usize,
    current_done_when: usize,
    question: usize,
    option: usize,
    checked: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnfinishedStep {
    pub id: String,
    pub title: String,
    pub status: StepStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FinishCheck {
    pub goal: String,
    pub requirements: Vec<String>,
    pub unfinished: Vec<UnfinishedStep>,
    pub blocked: Option<String>,
    /// 用了 covers 时，没有任何非 skipped 步骤认领的需求编号（1 起）。
    pub uncovered: Vec<usize>,
}

/// 一条存下来的计划（文档 + 行信息）。
#[derive(Clone, Debug, PartialEq)]
pub struct StoredPlan {
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub document: PlanDocument,
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
    /// 用户把哪一个版本从任务看板清掉了。等于 `version` 时不进看板；
    /// 计划一写回版本号就 +1，这条计划自动重新出现。
    pub board_hidden_version: i64,
    /// 非 0 表示这份计划已经被结束（用户/模型主动收掉，不是自然完成）。
    /// 结束后的计划不再注入上下文、不再做收尾核对，只在看板/历史里留档。
    pub ended_at: i64,
}

/// 前端拿到的完整计划，附带算好的进度。前端**不自己算**这些：状态标记的
/// 判定和注入用的是同一份代码，界面显示「第 2/5 步」和模型眼前那句必须一致。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlanView {
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub goal: String,
    pub requirements: Vec<String>,
    pub steps: Vec<PlanStep>,
    pub decisions: Vec<String>,
    pub assumptions: Vec<String>,
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub total_steps: usize,
    pub done_steps: usize,
    pub skipped_steps: usize,
    pub finished_steps: usize,
    /// 0 起的下标；`None` = 全部落定。
    pub current_step_index: Option<usize>,
    pub current_step_id: Option<String>,
    pub current_step_title: Option<String>,
    pub needs_input: bool,
    pub finished: bool,
    pub ended: bool,
}

impl PlanView {
    pub fn of(stored: &StoredPlan) -> Self {
        let doc = &stored.document;
        let current = doc.current_index();
        Self {
            session_id: stored.session_id.clone(),
            workspace_id: stored.workspace_id.clone(),
            goal: doc.goal.clone(),
            requirements: doc.requirements.clone(),
            steps: doc.steps.clone(),
            decisions: doc.decisions.clone(),
            assumptions: doc.assumptions.clone(),
            version: stored.version,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            total_steps: doc.steps.len(),
            done_steps: doc.done_steps(),
            skipped_steps: doc.skipped_steps(),
            finished_steps: doc.finished_steps(),
            current_step_index: current,
            current_step_id: current.map(|i| doc.steps[i].id.clone()),
            current_step_title: current.map(|i| doc.steps[i].title.clone()),
            needs_input: doc.blocked_step().is_some(),
            finished: doc.finished(),
            ended: stored.ended_at != 0,
        }
    }
}

/// 事件/列表用的轻量摘要。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlanSummary {
    pub session_id: String,
    pub goal: String,
    pub total_steps: usize,
    pub done_steps: usize,
    pub skipped_steps: usize,
    pub finished_steps: usize,
    pub current_step_index: Option<usize>,
    pub current_step_title: Option<String>,
    pub needs_input: bool,
    /// 有计划在跑（有一步是 `in_progress`）。任务看板用它区分「进行中」和
    /// 「还没开始」，只看 `current_step_index` 分不出来——它会退到第一个 pending。
    pub in_progress: bool,
    pub finished: bool,
    /// 用户或模型主动结束了这份计划（未完成步骤已记为 skipped）。
    pub ended: bool,
    pub updated_at: i64,
    pub version: i64,
    /// 用户把这一版从任务看板清掉了。计划一写回（版本号 +1）就恢复 false。
    pub board_hidden: bool,
}

impl PlanSummary {
    pub fn of(stored: &StoredPlan) -> Self {
        let view = PlanView::of(stored);
        Self {
            session_id: view.session_id,
            goal: view.goal,
            total_steps: view.total_steps,
            done_steps: view.done_steps,
            skipped_steps: view.skipped_steps,
            finished_steps: view.finished_steps,
            current_step_index: view.current_step_index,
            current_step_title: view.current_step_title,
            needs_input: view.needs_input,
            in_progress: stored
                .document
                .steps
                .iter()
                .any(|s| s.status == StepStatus::InProgress),
            finished: view.finished,
            ended: view.ended,
            updated_at: view.updated_at,
            version: view.version,
            board_hidden: stored.board_hidden_version == stored.version,
        }
    }
}

/// 保存成功之后回给模型的一小段回执。**不把整份计划再回灌一遍**：
/// 下一轮请求尾部本来就会带最新计划，这里重复只是白烧 token。
#[derive(Clone, Debug)]
pub struct PlanSaveReceipt {
    pub version: i64,
    pub total_steps: usize,
    pub done_steps: usize,
    pub skipped_steps: usize,
    pub current_step_index: Option<usize>,
    pub current_step_title: Option<String>,
    pub needs_input: bool,
    pub finished: bool,
    pub ended: bool,
}

impl PlanSaveReceipt {
    pub fn of(stored: &StoredPlan) -> Self {
        let view = PlanView::of(stored);
        Self {
            version: view.version,
            total_steps: view.total_steps,
            done_steps: view.done_steps,
            skipped_steps: view.skipped_steps,
            current_step_index: view.current_step_index,
            current_step_title: view.current_step_title,
            needs_input: view.needs_input,
            finished: view.finished,
            ended: view.ended,
        }
    }
}

/// 工具层和 agent 循环看到的计划通道。
///
/// 生产实现是 `deep::plan::PlanRuntime`（持有 DB 连接和一个内存快照）。
/// agent 循环本身不碰数据库，测试里可以给一个纯内存实现或者 `None`。
pub trait PlanAccess: Send + Sync {
    /// 这一轮请求尾部要带的计划块。没有计划时 `None`。
    fn context_block(&self) -> Option<String>;

    /// 模型保存整份计划。校验和落库都由实现负责；错误是一句可以回灌给模型的话。
    fn save(&self, document: PlanDocument) -> std::result::Result<PlanSaveReceipt, String>;

    /// 当前计划的整份文档。派活时用来核验 `step_id`，也给别的工具只读查看。
    fn document(&self) -> Option<PlanDocument>;

    /// 收尾核对：还有没有没落定的步骤。
    fn finish_check(&self) -> Option<FinishCheck>;

    /// 结束当前计划（未完成步骤记为 skipped）。幂等：已经结束过的直接返回。
    fn end(&self, reason: Option<&str>) -> std::result::Result<PlanSaveReceipt, String>;

    /// 这一轮动过计划（写回计划 / 给计划步骤派活）时标记一下。
    /// 收尾核对只在本轮碰过计划、或计划里确实有 in_progress 时才跑。
    fn mark_touched(&self) {}

    /// 这个会话有没有正在跑的后台执行者。
    ///
    /// 有的话最终回答不再催核对：计划里留着的 `in_progress` 是「等子 Agent
    /// 回来」，不是模型漏了一步。默认 `false`，纯内存实现不用关心。
    fn has_running_executor(&self) -> bool {
        false
    }

    /// 计划停下来等用户回答之后，用户是不是又发过消息。
    ///
    /// 只按时间戳判断，**不判断**那条消息是不是真的回答了 blocked 问题——
    /// 这个判断留给模型。生产实现见 [`user_message_after_block`]；纯内存
    /// 实现默认 `false`，不需要关心。
    fn user_message_after_block(&self) -> bool {
        false
    }
}

/// 计划停下来等用户回答之后，用户是不是又发过消息。
///
/// 条件有两个：计划当前确实停在 blocked，且最新一条用户消息晚于计划写回
/// 的时间。计划一被写回（解除 blocked，或换成一条新的 blocked 问题），
/// `updated_at` 就会晚于用户消息，条件自动失效——不会把新问题误当成
/// 「用户已经答过」。
pub fn user_message_after_block(latest_user_at: i64, stored: &StoredPlan) -> bool {
    stored.document.blocked_step().is_some() && latest_user_at > stored.updated_at
}

// ─────────────────────────── 存储 ───────────────────────────

pub fn load(conn: &Connection, session_id: &str) -> Option<StoredPlan> {
    let row: Option<(String, Option<String>, String, i64, i64, i64, i64, i64)> = conn
        .query_row(
            "SELECT session_id, workspace_id, document_json, version, created_at, updated_at,
                    board_hidden_version, ended_at
             FROM plans WHERE session_id = ?1",
            params![session_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .optional()
        .ok()?;
    let (sid, workspace_id, json, version, created_at, updated_at, board_hidden_version, ended_at) =
        row?;
    let document: PlanDocument = match serde_json::from_str(&json) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[kivai] 会话 {sid} 的计划读不出来，当作没有：{e}");
            return None;
        }
    };
    Some(StoredPlan {
        session_id: sid,
        workspace_id,
        document,
        version,
        created_at,
        updated_at,
        board_hidden_version,
        ended_at,
    })
}

/// 保存/覆盖一个会话的计划。版本号只在成功写入时 +1。
/// 写回一份新计划会把旧的「已结束」标记清掉——换新任务直接整份覆盖。
pub fn save(
    conn: &Connection,
    session_id: &str,
    workspace_id: Option<&str>,
    document: &PlanDocument,
) -> Result<StoredPlan> {
    document
        .validate()
        .map_err(|errors| crate::error::KivaiError::Msg(errors.join("\n")))?;
    let now = now_ms();
    conn.execute(
        "INSERT INTO plans
           (session_id, workspace_id, document_json, version, created_at, updated_at,
            board_hidden_version, ended_at)
         VALUES (?1, ?2, ?3, 1, ?4, ?4, 0, 0)
         ON CONFLICT(session_id) DO UPDATE SET
           workspace_id = excluded.workspace_id,
           document_json = excluded.document_json,
           version = plans.version + 1,
           updated_at = excluded.updated_at,
           ended_at = 0",
        params![session_id, workspace_id, serde_json::to_string(document)?, now],
    )?;
    load(conn, session_id).ok_or_else(|| {
        crate::error::KivaiError::Msg("计划刚写进去却读不出来，数据库可能有问题。".into())
    })
}

/// 结束一份还没落定的计划：所有未落定步骤改成 `skipped` 并写上原因，
/// `ended_at` 记下结束时间。结束后的计划不再注入上下文、不再做收尾核对，
/// 但文档和记录保留在看板/历史里。已经结束过的直接返回，不重复改版本号。
pub fn end(conn: &Connection, session_id: &str, reason: Option<&str>) -> Result<StoredPlan> {
    let stored = load(conn, session_id).ok_or_else(|| {
        crate::error::KivaiError::Msg("这个会话没有执行计划，没法结束。".into())
    })?;
    if stored.ended_at != 0 {
        return Ok(stored);
    }
    if stored.document.finished() {
        return Err(crate::error::KivaiError::Msg(
            "计划已经全部落定，不需要再结束。".into(),
        ));
    }
    let reason = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("计划已结束");
    let reason = truncate(reason, MAX_NOTE_CHARS);
    let mut document = stored.document.clone();
    for step in &mut document.steps {
        if step.status == StepStatus::Skipped {
            // 旧库里可能有早期没写 note 的 skipped，顺带补上原因，避免整份校验失败。
            if step
                .note
                .as_deref()
                .map(|n| n.trim().is_empty())
                .unwrap_or(true)
            {
                step.note = Some(reason.clone());
            }
            continue;
        }
        if step.status.is_finished() {
            continue;
        }
        let existing = step
            .note
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        let note = match existing {
            Some(existing) => {
                let budget = MAX_NOTE_CHARS.saturating_sub(chars(&reason) + 1);
                if budget > 1 {
                    format!("{}；{reason}", truncate(existing, budget))
                } else {
                    reason.clone()
                }
            }
            None => reason.clone(),
        };
        step.status = StepStatus::Skipped;
        step.blocked = None;
        step.note = Some(note);
    }
    document
        .validate()
        .map_err(|errors| crate::error::KivaiError::Msg(errors.join("\n")))?;
    let now = now_ms();
    conn.execute(
        "UPDATE plans
         SET document_json = ?2, version = version + 1, updated_at = ?3, ended_at = ?3
         WHERE session_id = ?1",
        params![session_id, serde_json::to_string(&document)?, now],
    )?;
    load(conn, session_id).ok_or_else(|| {
        crate::error::KivaiError::Msg("计划刚结束却读不出来，数据库可能有问题。".into())
    })
}

/// 用户从 `blocked` 问题的选项里选了一项。
///
/// 把选择写进 `decisions`、把该步改回 `in_progress`、清掉 `blocked`，然后整份
/// 保存。返回选中的选项文字。这三件事必须一起做：只清 `blocked` 而不记决策，
/// 模型下一轮会忘了用户选了什么；只记决策而不清 `blocked`，卡片会一直挂着。
///
/// 这是**用户直接确认**的入口（点卡片），不经过模型写回。计划不在等回答、
/// 步骤对不上、下标越界都报错——宁可让界面把卡片留着，也不猜一个选项。
pub fn answer_blocked(
    conn: &Connection,
    session_id: &str,
    step_id: &str,
    option_index: usize,
) -> Result<(StoredPlan, String)> {
    let stored = load(conn, session_id).ok_or_else(|| {
        crate::error::KivaiError::Msg("这个会话没有执行计划，没法按选项回答。".into())
    })?;
    let index = stored
        .document
        .steps
        .iter()
        .position(|s| s.id == step_id)
        .ok_or_else(|| {
            crate::error::KivaiError::Msg(
                "计划里找不到这一步，可能已经被更新了。直接打字回答也可以。".into(),
            )
        })?;
    let (option, step_prefix, decision) = {
        let step = &stored.document.steps[index];
        if step.status != StepStatus::Blocked {
            return Err(crate::error::KivaiError::Msg(
                "这一步已经不在等回答了，可能已经继续执行。直接打字补充即可。".into(),
            ));
        }
        let question = step.blocked.as_ref().ok_or_else(|| {
            crate::error::KivaiError::Msg("这一步标着 blocked，但没有记录问题。".into())
        })?;
        let option = question
            .options
            .get(option_index)
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .ok_or_else(|| {
                crate::error::KivaiError::Msg(
                    "这个选项已经变了，请按界面上现在的选项重新选。".into(),
                )
            })?;
        // 决策里带上步骤和问题上下文；选项本身一个字都不能截（用户点的就是它）。
        // 预算固定：步骤 id + 上下文 + 「选：选项」总长不超过 MAX_CONTEXT_CHARS。
        let step_prefix = format!("步骤 {}：", step.id.trim());
        let tail = format!("选：{option}");
        let remaining =
            MAX_CONTEXT_CHARS.saturating_sub(chars(&step_prefix) + chars(&tail) + 3);
        let title = step.title.trim();
        let q = question.question.trim();
        let context_full = if q.is_empty() {
            title.to_string()
        } else {
            format!("{title}：{q}")
        };
        let context = truncate(&context_full, remaining);
        let decision = if context.is_empty() {
            format!("{step_prefix}{tail}")
        } else {
            format!("{step_prefix}{context} → {tail}")
        };
        (option, step_prefix, decision)
    };

    let mut document = stored.document.clone();
    // 同一步被反复选择时替换旧决策，不堆重复项；其它步骤的决策不动。
    if let Some(pos) = document
        .decisions
        .iter()
        .position(|d| d.starts_with(&step_prefix))
    {
        document.decisions[pos] = decision;
    } else {
        if document.decisions.len() >= MAX_DECISIONS {
            return Err(crate::error::KivaiError::Msg(format!(
                "decisions 已经有 {MAX_DECISIONS} 条（上限），没法再记下这次选择。\
                 请先让模型在计划里合并或精简 decisions，再重新选择。"
            )));
        }
        document.decisions.push(decision);
    }
    document.steps[index].status = StepStatus::InProgress;
    document.steps[index].blocked = None;
    let saved = save(conn, session_id, stored.workspace_id.as_deref(), &document)?;
    Ok((saved, option))
}

pub fn delete(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute("DELETE FROM plans WHERE session_id = ?1", params![session_id])?;
    Ok(())
}

// ── 任务看板的清理 ──
//
// 用户定的是「只从看板移除，不删计划」（2026-11-22）：浮层、会话历史和模型
// 下一轮看到的计划都照旧。所以这里只写 `board_hidden_version`，不碰正文。

/// 把这条会话的**当前版本**从任务看板清掉。返回 false = 没有计划或已经清过。
pub fn hide_from_board(conn: &Connection, session_id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE plans SET board_hidden_version = version
         WHERE session_id = ?1 AND board_hidden_version <> version",
        params![session_id],
    )?;
    Ok(n > 0)
}

/// 把所有**已完成**的计划从看板清掉，返回清了几条。
///
/// 「已完成」是从文档算出来的（`PlanDocument::finished`），SQL 判断不了，
/// 所以先读摘要再逐条标。一个会话一行，量级就是会话数。
pub fn hide_finished_from_board(conn: &Connection) -> Result<usize> {
    let finished: Vec<String> = list_summaries(conn)?
        .into_iter()
        .filter(|s| (s.finished || s.ended) && !s.board_hidden)
        .map(|s| s.session_id)
        .collect();
    let mut hidden = 0;
    for sid in finished {
        hidden += conn.execute(
            "UPDATE plans SET board_hidden_version = version WHERE session_id = ?1",
            params![sid],
        )?;
    }
    Ok(hidden)
}

/// 所有会话的计划摘要，按更新时间倒序。给任务看板和左栏会话提示用。
pub fn list_summaries(conn: &Connection) -> Result<Vec<PlanSummary>> {
    let mut stmt = conn.prepare(
        "SELECT session_id, workspace_id, document_json, version, created_at, updated_at,
                board_hidden_version, ended_at
         FROM plans ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            sid,
            workspace_id,
            json,
            version,
            created_at,
            updated_at,
            board_hidden_version,
            ended_at,
        ) = row?;
        let Ok(document) = serde_json::from_str::<PlanDocument>(&json) else {
            continue;
        };
        out.push(PlanSummary::of(&StoredPlan {
            session_id: sid,
            workspace_id,
            document,
            version,
            created_at,
            updated_at,
            board_hidden_version,
            ended_at,
        }));
    }
    Ok(out)
}

// ─────────────────────────── 小工具 ───────────────────────────

pub fn chars(s: &str) -> usize {
    s.chars().count()
}

/// 按字符截断，不破坏 UTF-8；被截过就补一个省略号。
pub fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        if max > 1 {
            out.pop();
            out.push('…');
        } else {
            out = "…".to_string();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: &str, status: StepStatus) -> PlanStep {
        PlanStep {
            id: id.into(),
            title: format!("做 {id}"),
            done_when: format!("{id} 有可验证的结果"),
            status,
            note: None,
            covers: Vec::new(),
            blocked: None,
        }
    }

    fn doc(steps: Vec<PlanStep>) -> PlanDocument {
        PlanDocument {
            goal: "完成登录页".into(),
            requirements: vec!["能登录".into(), "失败有提示".into()],
            steps,
            decisions: Vec::new(),
            assumptions: Vec::new(),
        }
    }

    #[test]
    fn done_when_is_required() {
        let mut d = doc(vec![step("a", StepStatus::Pending)]);
        d.steps[0].done_when = "  ".into();
        let errors = d.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("done_when")), "{errors:?}");
    }

    #[test]
    fn only_one_step_can_be_in_progress() {
        let d = doc(vec![
            step("a", StepStatus::InProgress),
            step("b", StepStatus::InProgress),
        ]);
        let errors = d.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("in_progress")), "{errors:?}");
    }

    #[test]
    fn only_one_blocked_and_it_needs_evidence() {
        let mut d = doc(vec![step("a", StepStatus::Blocked)]);
        d.steps[0].blocked = Some(BlockedQuestion {
            question: "用哪种登录方式？".into(),
            options: vec!["密码".into(), "验证码".into()],
            checked: Vec::new(),
        });
        let errors = d.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("checked")), "{errors:?}");
    }

    #[test]
    fn blocked_cannot_coexist_with_in_progress() {
        let mut d = doc(vec![
            step("a", StepStatus::Blocked),
            step("b", StepStatus::InProgress),
        ]);
        d.steps[0].blocked = Some(BlockedQuestion {
            question: "选哪个？".into(),
            options: Vec::new(),
            checked: vec!["查了配置".into()],
        });
        let errors = d.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("停下来")), "{errors:?}");
    }

    #[test]
    fn user_message_after_block_needs_blocked_and_newer_message() {
        let mut d = doc(vec![step("a", StepStatus::Blocked)]);
        d.steps[0].blocked = Some(BlockedQuestion {
            question: "用哪种登录方式？".into(),
            options: vec!["密码".into(), "验证码".into()],
            checked: vec!["查了现有配置".into()],
        });
        let stored = StoredPlan {
            session_id: "s".into(),
            workspace_id: None,
            document: d,
            version: 2,
            created_at: 100,
            updated_at: 200,
            board_hidden_version: 0,
            ended_at: 0,
        };

        assert!(user_message_after_block(201, &stored));
        assert!(!user_message_after_block(200, &stored));
        assert!(!user_message_after_block(150, &stored));

        // 计划已经解除 blocked：之后用户发什么都不该再提醒「回答 blocked 问题」。
        let mut unblocked = stored.clone();
        unblocked.document.steps[0].status = StepStatus::Pending;
        unblocked.document.steps[0].blocked = None;
        assert!(!user_message_after_block(300, &unblocked));
    }

    #[test]
    fn current_prefers_in_progress_then_blocked_then_pending() {
        let d = doc(vec![
            step("a", StepStatus::Done),
            step("b", StepStatus::Pending),
            step("c", StepStatus::InProgress),
        ]);
        assert_eq!(d.current_index(), Some(2));
        let d = doc(vec![
            step("a", StepStatus::Pending),
            step("b", StepStatus::Blocked),
        ]);
        assert_eq!(d.current_index(), Some(1));
    }

    #[test]
    fn finished_means_every_step_done_or_skipped() {
        let d = doc(vec![
            step("a", StepStatus::Done),
            step("b", StepStatus::Skipped),
        ]);
        assert!(d.finished());
        assert!(d.finish_check().is_none());
    }

    #[test]
    fn finish_check_lists_unfinished_steps() {
        let d = doc(vec![
            step("a", StepStatus::Done),
            step("b", StepStatus::InProgress),
            step("c", StepStatus::Pending),
        ]);
        let check = d.finish_check().unwrap();
        assert_eq!(check.unfinished.len(), 2);
        assert!(check.blocked.is_none());
    }

    #[test]
    fn injection_keeps_current_done_when_and_stays_within_hard_limit() {
        let mut steps: Vec<PlanStep> = (0..MAX_STEPS)
            .map(|i| {
                step(
                    &format!("s{i}"),
                    if i < 15 {
                        StepStatus::Done
                    } else {
                        StepStatus::Pending
                    },
                )
            })
            .collect();
        steps[15].done_when = "跑测试，全部通过".into();
        let mut d = doc(steps);
        d.goal = "一个很长很长的目标".repeat(20);
        d.decisions = vec!["决定一".repeat(30); 12];
        let block = d.render_for_context();
        assert!(chars(&block) <= INJECT_HARD_CHARS, "{}", chars(&block));
        assert!(block.contains("跑测试，全部通过"), "{block}");
    }

    #[test]
    fn compaction_keeps_every_decision_and_requirement() {
        let steps: Vec<PlanStep> = (0..MAX_STEPS)
            .map(|i| {
                step(
                    &format!("s{i}"),
                    if i < 10 {
                        StepStatus::Done
                    } else {
                        StepStatus::Pending
                    },
                )
            })
            .collect();
        let mut d = doc(steps);
        d.goal = "一个很长很长的目标".repeat(20);
        d.requirements = (0..MAX_REQUIREMENTS)
            .map(|i| format!("第 {i} 条需求：用户要求的原始事情"))
            .collect();
        d.decisions = (0..MAX_DECISIONS)
            .map(|i| format!("决定{i}：用户已经定过、不许重问的事项"))
            .collect();
        d.assumptions = (0..MAX_ASSUMPTIONS)
            .map(|i| format!("假设{i}：暂时按这个做，冲突时再问"))
            .collect();

        let block = d.render_for_context();
        assert!(chars(&block) <= INJECT_HARD_CHARS, "{}", chars(&block));
        // 用户答过的和原始需求**一条都不能丢**：丢了模型就会重问或漏验收。
        for i in 0..MAX_DECISIONS {
            assert!(block.contains(&format!("决定{i}")), "丢了决定{i}：{block}");
        }
        for i in 1..=MAX_REQUIREMENTS {
            assert!(block.contains(&format!("R{i} ")), "丢了需求 R{i}：{block}");
        }
    }

    #[test]
    fn injection_never_drops_blocked_question() {
        let mut d = doc(vec![step("a", StepStatus::Blocked)]);
        d.steps[0].blocked = Some(BlockedQuestion {
            question: "用哪个数据库？".into(),
            options: vec!["SQLite".into(), "Postgres".into()],
            checked: vec!["看了 package.json".into()],
        });
        let block = d.render_for_context();
        assert!(block.contains("用哪个数据库？"), "{block}");
        assert!(block.contains("看了 package.json"), "{block}");
    }

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().expect("内存库");
        conn.execute_batch(
            "CREATE TABLE plans (
                session_id TEXT PRIMARY KEY,
                workspace_id TEXT,
                document_json TEXT NOT NULL,
                version INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                board_hidden_version INTEGER NOT NULL DEFAULT 0,
                ended_at INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn save_roundtrips_workspace_and_increments_version() {
        let conn = mem();
        let mut d = doc(vec![step("a", StepStatus::InProgress)]);
        d.decisions = vec!["用密码登录".into()];
        let first = save(&conn, "s1", Some("dir:C:/proj"), &d).unwrap();
        assert_eq!(first.version, 1);
        assert_eq!(first.document.decisions, vec!["用密码登录".to_string()]);

        d.steps[0].status = StepStatus::Done;
        let second = save(&conn, "s1", Some("dir:C:/proj"), &d).unwrap();
        assert_eq!(second.version, 2);

        let loaded = load(&conn, "s1").unwrap();
        assert_eq!(loaded.workspace_id.as_deref(), Some("dir:C:/proj"));
        assert_eq!(loaded.document.steps[0].status, StepStatus::Done);
        assert_eq!(loaded.version, 2);
    }

    #[test]
    fn invalid_plan_does_not_touch_what_is_stored() {
        let conn = mem();
        let d = doc(vec![step("a", StepStatus::Pending)]);
        save(&conn, "s1", None, &d).unwrap();
        let mut bad = d.clone();
        bad.steps[0].done_when = " ".into();
        assert!(save(&conn, "s1", None, &bad).is_err());
        let loaded = load(&conn, "s1").unwrap();
        assert_eq!(loaded.version, 1, "校验失败不能把版本号推进");
        assert_eq!(loaded.document.steps[0].status, StepStatus::Pending);
    }

    #[test]
    fn delete_removes_the_plan() {
        let conn = mem();
        let d = doc(vec![step("a", StepStatus::Pending)]);
        save(&conn, "s1", None, &d).unwrap();
        delete(&conn, "s1").unwrap();
        assert!(load(&conn, "s1").is_none());
    }

    #[test]
    fn hiding_from_board_keeps_the_plan_and_a_new_version_brings_it_back() {
        let conn = mem();
        let d = doc(vec![step("a", StepStatus::Pending)]);
        save(&conn, "s1", None, &d).unwrap();
        assert!(hide_from_board(&conn, "s1").unwrap());
        let hidden = load(&conn, "s1").unwrap();
        assert!(PlanSummary::of(&hidden).board_hidden);
        assert_eq!(hidden.document.steps[0].status, StepStatus::Pending, "清理不碰正文");

        // 模型写回一次：版本 +1，旧标记失效，看板重新显示。
        let mut next = d.clone();
        next.steps[0].status = StepStatus::InProgress;
        save(&conn, "s1", None, &next).unwrap();
        assert!(!PlanSummary::of(&load(&conn, "s1").unwrap()).board_hidden);
    }

    #[test]
    fn hiding_finished_only_touches_finished_plans() {
        let conn = mem();
        save(&conn, "done", None, &doc(vec![step("a", StepStatus::Done)])).unwrap();
        save(
            &conn,
            "open",
            None,
            &doc(vec![step("a", StepStatus::InProgress)]),
        )
        .unwrap();
        assert_eq!(hide_finished_from_board(&conn).unwrap(), 1);
        assert!(PlanSummary::of(&load(&conn, "done").unwrap()).board_hidden);
        assert!(!PlanSummary::of(&load(&conn, "open").unwrap()).board_hidden);
    }

    #[test]
    fn skipped_requires_a_reason_note() {
        let d = doc(vec![step("a", StepStatus::Skipped)]);
        let errors = d.validate().unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("skipped") && e.contains("note")),
            "{errors:?}"
        );
        let mut ok = d.clone();
        ok.steps[0].note = Some("需求取消了".into());
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
    }

    #[test]
    fn header_counts_done_and_skipped_as_finished_with_breakdown() {
        let mut skipped = step("b", StepStatus::Skipped);
        skipped.note = Some("不需要了".into());
        let d = doc(vec![step("a", StepStatus::Done), skipped]);
        let block = d.render_for_context();
        assert!(block.contains("2/2 步已落定"), "{block}");
        assert!(block.contains("完成 1、跳过 1"), "{block}");
    }

    #[test]
    fn worst_case_plan_keeps_protected_fields_within_hard_limit() {
        let mut steps: Vec<PlanStep> = (0..MAX_STEPS)
            .map(|i| {
                let mut s = step(
                    &format!("step{:02}{}", i, "x".repeat(25)),
                    if i == MAX_STEPS - 1 {
                        StepStatus::Blocked
                    } else if i < MAX_STEPS - 6 {
                        StepStatus::Done
                    } else {
                        StepStatus::Pending
                    },
                );
                s.title = format!("步骤{i:02}标题{}", "题".repeat(74));
                s.done_when = format!("完成标准开始{i:02}{}", "准".repeat(190));
                s
            })
            .collect();
        let last = steps.len() - 1;
        steps[last].blocked = Some(BlockedQuestion {
            question: format!("问题开始：{}", "问".repeat(195)),
            options: (1..=MAX_BLOCKED_OPTIONS)
                .map(|i| format!("选项{i}{}", "选".repeat(77)))
                .collect(),
            checked: (1..=MAX_CHECKED_ITEMS)
                .map(|i| format!("已查{i}{}", "查".repeat(77)))
                .collect(),
        });
        let mut d = doc(steps);
        d.goal = format!("目标开始{}", "标".repeat(196));
        d.requirements = (0..MAX_REQUIREMENTS)
            .map(|i| format!("需求{i:02}{}", "求".repeat(76)))
            .collect();
        d.decisions = (0..MAX_DECISIONS)
            .map(|i| format!("决策{i:02}{}", "定".repeat(156)))
            .collect();
        d.assumptions = (0..MAX_ASSUMPTIONS)
            .map(|i| format!("假设{i:02}{}", "设".repeat(156)))
            .collect();
        assert!(d.validate().is_ok(), "{:?}", d.validate());

        let block = d.render_for_context();
        assert!(
            chars(&block) <= INJECT_HARD_CHARS,
            "{} 字：{block}",
            chars(&block)
        );
        for needle in [
            "目标开始",
            "R1 ",
            "R10 ",
            "决策00",
            "决策11",
            "假设00",
            "假设11",
            "问题开始",
            "选项1",
            "选项4",
            "已查1",
            "已查6",
            "完成标准开始",
            "done_when",
        ] {
            assert!(block.contains(needle), "丢了「{needle}」：{block}");
        }
        assert!(block.contains(&format!("step{:02}", MAX_STEPS - 1)), "{block}");
    }

    #[test]
    fn finish_check_uncovered_only_when_covers_is_used() {
        let mut d = doc(vec![step("a", StepStatus::InProgress)]);
        d.requirements = vec!["一".into(), "二".into()];
        assert!(d.finish_check().unwrap().uncovered.is_empty());

        d.steps[0].covers = vec![0];
        assert_eq!(d.finish_check().unwrap().uncovered, vec![2]);

        d.steps.push(step("b", StepStatus::Skipped));
        d.steps[1].covers = vec![1];
        d.steps[1].note = Some("跳过了".into());
        assert_eq!(d.finish_check().unwrap().uncovered, vec![2]);
    }

    #[test]
    fn end_skips_unfinished_steps_and_is_idempotent() {
        let conn = mem();
        let mut d = doc(vec![
            step("a", StepStatus::Done),
            step("b", StepStatus::InProgress),
            step("c", StepStatus::Pending),
        ]);
        d.steps[1].note = Some("做到一半".into());
        save(&conn, "s1", None, &d).unwrap();
        let ended = end(&conn, "s1", Some("换题了")).unwrap();
        assert_ne!(ended.ended_at, 0);
        assert!(ended.document.finished());
        assert_eq!(ended.version, 2);
        for i in [1, 2] {
            assert_eq!(ended.document.steps[i].status, StepStatus::Skipped);
            let note = ended.document.steps[i].note.as_deref().unwrap_or("");
            assert!(note.contains("换题了"), "{note}");
        }
        assert!(ended.document.validate().is_ok());
        assert!(PlanSummary::of(&ended).ended);

        let again = end(&conn, "s1", None).unwrap();
        assert_eq!(again.version, 2, "已结束的不重复推进版本");
        assert_eq!(again.ended_at, ended.ended_at);

        // 换新任务整份写回：ended 标记清掉，重新成为活跃计划。
        let fresh = doc(vec![step("n", StepStatus::InProgress)]);
        let saved = save(&conn, "s1", None, &fresh).unwrap();
        assert_eq!(saved.ended_at, 0);
        assert_eq!(saved.version, 3);
        assert!(!PlanSummary::of(&saved).ended);
    }

    #[test]
    fn end_rejects_plan_that_is_already_finished() {
        let conn = mem();
        let d = doc(vec![step("a", StepStatus::Done)]);
        save(&conn, "s1", None, &d).unwrap();
        assert!(end(&conn, "s1", Some("不用了")).is_err());
    }

    #[test]
    fn answer_blocked_records_context_and_keeps_option_whole() {
        let conn = mem();
        let long_option = format!("选项{}", "长".repeat(78));
        let mut d = doc(vec![step("s1", StepStatus::Blocked)]);
        d.steps[0].title = "实现登录方式".into();
        d.steps[0].blocked = Some(BlockedQuestion {
            question: "用哪种登录方式？".into(),
            options: vec![long_option.clone(), "验证码".into()],
            checked: vec!["查了现有配置".into()],
        });
        save(&conn, "s1", None, &d).unwrap();
        let (saved, option) = answer_blocked(&conn, "s1", "s1", 0).unwrap();
        assert_eq!(option, long_option);
        let decision = saved.document.decisions.last().unwrap();
        assert!(decision.contains("步骤 s1："), "{decision}");
        assert!(decision.contains("实现登录方式"), "{decision}");
        assert!(decision.contains("用哪种登录方式"), "{decision}");
        assert!(decision.contains(&long_option), "选项不能被截：{decision}");
        assert!(chars(decision) <= MAX_CONTEXT_CHARS, "{}", chars(decision));

        // 同一步重新 blocked 后再选另一项：替换旧决策，不新增一条。
        let mut again = saved.document.clone();
        again.steps[0].status = StepStatus::Blocked;
        again.steps[0].blocked = Some(BlockedQuestion {
            question: "再确认一下？".into(),
            options: vec!["密码".into(), "验证码".into()],
            checked: vec!["看过配置".into()],
        });
        save(&conn, "s1", None, &again).unwrap();
        let (saved2, _) = answer_blocked(&conn, "s1", "s1", 1).unwrap();
        assert_eq!(saved2.document.decisions.len(), 1);
        assert!(saved2.document.decisions[0].contains("选：验证码"));
    }

    #[test]
    fn answer_blocked_errors_instead_of_dropping_oldest_decision_when_full() {
        let conn = mem();
        let mut d = doc(vec![step("s1", StepStatus::Blocked)]);
        d.steps[0].blocked = Some(BlockedQuestion {
            question: "选哪个？".into(),
            options: vec!["甲".into(), "乙".into()],
            checked: vec!["查过".into()],
        });
        d.decisions = (0..MAX_DECISIONS)
            .map(|i| format!("旧决定{i}"))
            .collect();
        save(&conn, "s1", None, &d).unwrap();
        let err = answer_blocked(&conn, "s1", "s1", 0).unwrap_err();
        assert!(err.to_string().contains("decisions"), "{err}");
        let loaded = load(&conn, "s1").unwrap();
        assert_eq!(loaded.document.decisions.len(), MAX_DECISIONS);
        assert_eq!(loaded.document.decisions[0], "旧决定0");
        assert_eq!(loaded.document.steps[0].status, StepStatus::Blocked);
    }

    #[test]
    fn summaries_are_computed_from_the_same_state_as_injection() {
        let stored = StoredPlan {
            session_id: "s".into(),
            workspace_id: Some("dir:C:/x".into()),
            document: doc(vec![
                step("a", StepStatus::Done),
                step("b", StepStatus::InProgress),
            ]),
            version: 3,
            created_at: 1,
            updated_at: 2,
            board_hidden_version: 0,
            ended_at: 0,
        };
        let summary = PlanSummary::of(&stored);
        assert_eq!(summary.total_steps, 2);
        assert_eq!(summary.done_steps, 1);
        assert_eq!(summary.current_step_index, Some(1));
        assert!(!summary.finished);
    }
}
