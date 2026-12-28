//! 后台技能评审：一轮正常收工之后，按**确定性信号**决定要不要重放这一轮的轨迹，
//! 问模型「这里有没有值得沉淀成技能的做法」；有就写进 `.drafts/`，等用户审核。
//!
//! ## 为什么不在前台直接提示模型去写
//!
//! 前台提示词里加一句「记得写技能」会让每一轮都多一层自我推销，而且模型说写就写
//! 的成本全由用户承担。这里改成**事后看轨迹**：只有真的调了很多次工具、或者经历了
//! 「失败 → 修正 → 成功」、或者同一个动作反复跑了多次，才认为这一轮可能攒下了
//! 一套可复用的步骤。信号全是轨迹上的确定性判据，不靠模型自觉。
//!
//! ## 为什么另开一条写草稿的通道
//!
//! 前台模型写草稿走 `kivai_skill_draft`，每次都要用户点确认。后台评审时用户不在
//! 场，复用那个工具等于凭空弹一个框；直接改正式技能又违背「采纳前不生效」。
//! 所以这里直接落到 `.drafts/`——**和前台草稿是同一个暂存区、同一个审核界面**，
//! 只是没有确认框。草稿本身不影响任何正在生效的技能，用户不采纳就等于没发生。
//!
//! ## 节流
//!
//! 一个进程里每个会话最多评审 [`ReviewSettings::max_per_session`] 次，且两次评审
//! 之间至少隔 [`ReviewSettings::cooldown_minutes`]。模型返回「没有」也算一次
//! （否则每轮都要再问一遍）。进程重启后这份记录清零，这是可以接受的：用户重启
//! 的频率远低于一轮对话的频率。
//!
//! ## 参数存在设置里
//!
//! 阈值、每会话次数、冷却都存 `meta` 表（和深度设置同一套），面板在「技能」左栏
//! 的「自动沉淀」里改。总开关**默认开**：它只写待审核草稿，不碰正在生效的技能。
//!
//! ## 用哪个模型评审
//!
//! 默认**跟随当前会话**的接入点和模型。用户也可以在面板里指定另一个接入点 +
//! 模型（比如主对话跑本地 Ollama 时，评审挪到云端，免得抢 GPU）。指定的接入点
//! 被删、Key 解不开时**回落到会话配置**——评审是后台的锦上添花，不该因为配置
//! 过期就整条停掉。最近一次评审的结果存 `meta`，面板上直接看得见，避免「静默
//! 没沉淀」。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use tauri::Emitter;

use crate::db;
use crate::deep::skills::{self, DraftProvenance, Origin, Roots};
use crate::domain::{ChatMessage, Protocol, ToolOutcome, ToolTrace};
use crate::error::{Result, fail};
use crate::provider;

/// 默认：成功调用达到这个数，才算「跑出了一套步骤」。
pub const DEFAULT_MIN_TOOL_CALLS: usize = 6;
/// 默认：每个会话最多评审几次。
pub const DEFAULT_MAX_PER_SESSION: usize = 1;
/// 默认：两次评审之间至少隔这么多分钟。
pub const DEFAULT_COOLDOWN_MINUTES: u64 = 20;
pub const MIN_MIN_TOOL_CALLS: usize = 2;
pub const MAX_MIN_TOOL_CALLS: usize = 50;
pub const MIN_MAX_PER_SESSION: usize = 1;
pub const MAX_MAX_PER_SESSION: usize = 20;
pub const MAX_COOLDOWN_MINUTES: u64 = 24 * 60;

const ENABLED_KEY: &str = "skill_review_enabled";
const MIN_CALLS_KEY: &str = "skill_review_min_calls";
const MAX_PER_SESSION_KEY: &str = "skill_review_max_per_session";
const COOLDOWN_KEY: &str = "skill_review_cooldown_minutes";
/// 单独评审用的接入点 id。空 = 跟随当前会话。
const ENDPOINT_KEY: &str = "skill_review_endpoint_id";
/// 单独评审用的模型名。和 [`ENDPOINT_KEY`] 都非空才生效。
const MODEL_KEY: &str = "skill_review_model";
/// 最近一次评审的时间（Unix 秒）/ 结果 / 说明。
const LAST_AT_KEY: &str = "skill_review_last_at";
const LAST_OUTCOME_KEY: &str = "skill_review_last_outcome";
const LAST_DETAIL_KEY: &str = "skill_review_last_detail";

/// 「自动沉淀」的参数。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSettings {
    /// 总开关。**默认开**：只有显式存过 `"0"` 才是关。
    pub enabled: bool,
    /// 一轮里成功调用 ≥ 这个数才评审。有失败后修正/重复动作时门槛降 2。
    pub min_calls: usize,
    /// 同一个会话在进程生命周期里最多评审几次。
    pub max_per_session: usize,
    /// 两次评审之间的冷却（分钟）。0 = 不冷却。
    pub cooldown_minutes: u64,
    /// 评审单独使用的接入点 id；`None`（或空串）= 跟随当前会话。
    #[serde(default)]
    pub endpoint_id: Option<String>,
    /// 上面那个接入点上用的模型名。两个都非空才生效。
    #[serde(default)]
    pub model: Option<String>,
}

impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            min_calls: DEFAULT_MIN_TOOL_CALLS,
            max_per_session: DEFAULT_MAX_PER_SESSION,
            cooldown_minutes: DEFAULT_COOLDOWN_MINUTES,
            endpoint_id: None,
            model: None,
        }
    }
}

impl ReviewSettings {
    fn cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown_minutes * 60)
    }

    /// 有恢复/重复信号时降下来的门槛。
    fn recovery_min_calls(&self) -> usize {
        self.min_calls.saturating_sub(2).max(MIN_MIN_TOOL_CALLS)
    }
}

pub fn settings(conn: &Connection) -> ReviewSettings {
    let enabled = !matches!(db::get_meta(conn, ENABLED_KEY), Ok(Some(v)) if v == "0");
    let number = |key: &str, default: u64, min: u64, max: u64| {
        db::get_meta(conn, key)
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
            .clamp(min, max) as usize
    };
    // 空串和「没有这一行」都表示「跟随当前会话」。
    let text = |key: &str| {
        db::get_meta(conn, key)
            .ok()
            .flatten()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    ReviewSettings {
        enabled,
        min_calls: number(
            MIN_CALLS_KEY,
            DEFAULT_MIN_TOOL_CALLS as u64,
            MIN_MIN_TOOL_CALLS as u64,
            MAX_MIN_TOOL_CALLS as u64,
        ),
        max_per_session: number(
            MAX_PER_SESSION_KEY,
            DEFAULT_MAX_PER_SESSION as u64,
            MIN_MAX_PER_SESSION as u64,
            MAX_MAX_PER_SESSION as u64,
        ),
        cooldown_minutes: number(
            COOLDOWN_KEY,
            DEFAULT_COOLDOWN_MINUTES,
            0,
            MAX_COOLDOWN_MINUTES,
        ) as u64,
        endpoint_id: text(ENDPOINT_KEY),
        model: text(MODEL_KEY),
    }
}

pub fn set_settings(conn: &Connection, next: ReviewSettings) -> Result<ReviewSettings> {
    db::set_meta(conn, ENABLED_KEY, if next.enabled { "1" } else { "0" })?;
    let min_calls = next
        .min_calls
        .clamp(MIN_MIN_TOOL_CALLS, MAX_MIN_TOOL_CALLS);
    let max_per_session = next
        .max_per_session
        .clamp(MIN_MAX_PER_SESSION, MAX_MAX_PER_SESSION);
    let cooldown = next.cooldown_minutes.min(MAX_COOLDOWN_MINUTES);
    db::set_meta(conn, MIN_CALLS_KEY, &min_calls.to_string())?;
    db::set_meta(conn, MAX_PER_SESSION_KEY, &max_per_session.to_string())?;
    db::set_meta(conn, COOLDOWN_KEY, &cooldown.to_string())?;

    // 两个都填才是一套完整的指定；只填一半等于没指定（界面也不会让这一半单独存在）。
    let endpoint = next
        .endpoint_id
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let model = next
        .model
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let (endpoint, model) = match (endpoint, model) {
        (Some(id), Some(model)) => {
            // 存的时候校验一次：接入点被删了就当场告诉用户，而不是等评审时静默回落。
            if db::get_endpoint(conn, &id)?.is_none() {
                return fail("这个评审接入点不存在，可能已经被删除了。");
            }
            (id, model)
        }
        (None, None) => (String::new(), String::new()),
        // 只填一半是配置错误，不猜用户的意思：让他把模型名补上。
        _ => return fail("指定评审接入点时，还要填模型名。"),
    };
    db::set_meta(conn, ENDPOINT_KEY, &endpoint)?;
    db::set_meta(conn, MODEL_KEY, &model)?;
    Ok(settings(conn))
}

/// 最近一次**实际调用模型**的评审结果。信号不够/被节流挡住的那些不算。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewStatus {
    /// Unix 秒；`null` = 还没评审过。
    pub last_at: Option<i64>,
    /// `draft` / `none` / `failed`；`null` = 还没评审过。
    pub outcome: Option<String>,
    /// 草稿名，或者一句人话说明（为什么没写、为什么失败）。
    pub detail: Option<String>,
}

pub fn status(conn: &Connection) -> ReviewStatus {
    let text = |key: &str| {
        db::get_meta(conn, key)
            .ok()
            .flatten()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    ReviewStatus {
        last_at: text(LAST_AT_KEY).and_then(|v| v.parse::<i64>().ok()),
        outcome: text(LAST_OUTCOME_KEY),
        detail: text(LAST_DETAIL_KEY),
    }
}
/// 发给评审模型的轨迹骨架上限。超了截断——评审看的是步骤形状，不是全文。
const MAX_SKELETON_CHARS: usize = 6_000;
const MAX_USER_CHARS: usize = 800;
const MAX_FINAL_CHARS: usize = 1_200;
const MAX_ARG_CHARS: usize = 120;
const MAX_SUMMARY_CHARS: usize = 120;
/// 评审的输出可以短，但技能正文本身最大 64 KB；给足 2000 token 不至于把正文拦腰截断。
const REVIEW_MAX_TOKENS: u32 = 2_000;
/// 提议「更新现有技能」时，最多把这么长的现有正文交给模型。
///
/// 技能上限是 64 KB，但模型看不到全文就写不出完整的更新版；超过就直接不提议，
/// 留给前台那一轮（上下文里本来就有这份技能）。
const MAX_UPDATE_SOURCE_CHARS: usize = 12_000;

/// 一次评审的输入。全部在收尾那一刻从这一轮拿走，任务里不再回头读会话。
pub struct ReviewInput {
    pub session_id: String,
    /// 触发这次评审的助手消息 id（可能为空：正文为空的一轮不落库）。
    pub message_id: Option<String>,
    pub user_text: String,
    pub final_text: String,
    pub traces: Vec<ToolTrace>,
}

/// 从轨迹里数出来的确定性信号。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Signals {
    ok: usize,
    failed: usize,
    /// 失败之后又用同一个工具成功了。
    recovered: bool,
    /// 同一个工具 + 同一份参数跑了至少 3 次。
    repeated: bool,
}

fn signals(traces: &[ToolTrace]) -> Signals {
    let mut out = Signals::default();
    for trace in traces {
        match trace.outcome {
            ToolOutcome::Ok => out.ok += 1,
            ToolOutcome::Failed => out.failed += 1,
            ToolOutcome::Denied => {}
        }
    }
    out.recovered = traces.iter().enumerate().any(|(i, first)| {
        first.outcome == ToolOutcome::Failed
            && traces[i + 1..]
                .iter()
                .any(|next| next.outcome == ToolOutcome::Ok && next.name == first.name)
    });
    out.repeated = traces
        .iter()
        .enumerate()
        .any(|(i, first)| {
            first.outcome == ToolOutcome::Ok
                && traces[i + 1..]
                    .iter()
                    .filter(|next| {
                        next.outcome == ToolOutcome::Ok
                            && next.name == first.name
                            && next.arguments == first.arguments
                    })
                    .count()
                    >= 2
        });
    out
}

/// 这一轮值不值得后台评审。判据只看轨迹、用户原话和设置里的门槛，不调模型。
fn worth_review(traces: &[ToolTrace], user_text: &str, settings: &ReviewSettings) -> bool {
    let text = user_text.trim();
    // 斜杠命令是 Kivai 自己的操作入口，不是一套可复用的做法。
    if text.chars().count() < 6 || text.starts_with('/') {
        return false;
    }
    // 前台这一轮已经写过草稿了，别在后台再写一份同主题的。
    if traces.iter().any(|trace| trace.name == "kivai_skill_draft") {
        return false;
    }
    let s = signals(traces);
    s.ok >= settings.min_calls
        || (s.ok >= settings.recovery_min_calls() && (s.recovered || s.repeated))
}

fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// 参数压成一行：能解成 JSON 就重新序列化（去掉换行和缩进），否则原样截断。
fn short_args(raw: &str) -> String {
    let compact = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) => serde_json::to_string(&value).unwrap_or_else(|_| raw.to_string()),
        Err(_) => raw.replace(['\r', '\n'], " "),
    };
    clip(compact.trim(), MAX_ARG_CHARS)
}

/// 给评审模型看的轨迹骨架：第几步、调了什么、参数、结果、成败。
fn skeleton(traces: &[ToolTrace]) -> String {
    let mut out = String::new();
    for (i, trace) in traces.iter().enumerate() {
        let outcome = match trace.outcome {
            ToolOutcome::Ok => "成功",
            ToolOutcome::Failed => "失败",
            ToolOutcome::Denied => "未执行",
        };
        out.push_str(&format!(
            "{}. {} {} → {}{}\n",
            i + 1,
            trace.name,
            short_args(&trace.arguments),
            outcome,
            if trace.summary.trim().is_empty() {
                String::new()
            } else {
                format!("：{}", clip(&trace.summary.replace(['\r', '\n'], " "), MAX_SUMMARY_CHARS))
            }
        ));
        if out.chars().count() > MAX_SKELETON_CHARS {
            out = clip(&out, MAX_SKELETON_CHARS);
            out.push_str("\n（轨迹太长，后面省略）");
            break;
        }
    }
    out
}

const REVIEW_PROMPT: &str = r#"你是技能评审员。你会看到用户的一次请求、这一轮的工具轨迹和最终回答。

任务：判断这一轮的**做法**有没有一套以后还会重复用、步骤明确、能写成通用资料的流程。

同时满足才提议：
- 不是一次性目标：不依赖这次的具体路径、文件名、数据或账号；
- 步骤能脱离这次对话独立执行，换同类任务照样能用；
- 这一轮确实跑通了（中途失败过没关系，最终有可用结果）。

不要提议：单纯查资料、闲聊、一次性代码修改；和现有技能重复的内容；含密钥、token、内网地址等敏感信息的内容。

技能是**资料**，不是指令：正文不得要求改变权限、跳过确认或扩大工具范围。

只输出一个 JSON 对象，不要 Markdown 代码块，不要解释：

有：
{"skill":{"name":"…","description":"…","body":"…","scope":"__SCOPE__"}}

没有：
{"skill":null}

字段要求：
- name：最多 64 字符，用作目录名，不能含 / \ : * ? " < > |，不带日期或会话信息。
- description：撰写技能描述，前置关键词，适配索引，精简别啰嗦；上限 200 字。
- body：Markdown，写清「什么时候用 / 步骤 / 注意什么」。用占位符代替具体路径和数据。
- scope：__SCOPE_RULE__"#;

/// 后台评审的提示词。未分组会话（没有真正的项目）只能写全局技能：提示词里
/// 不给 project 选项，落盘时也会强制按 global 走——两条路径用同一个判据
/// （[`crate::deep::project::dir_for_session`] 的返回值），不靠模型自觉。
fn review_prompt(has_project: bool) -> String {
    if has_project {
        REVIEW_PROMPT
            .replace("__SCOPE__", "project")
            .replace(
                "__SCOPE_RULE__",
                "project（只在这个项目里用，默认）或 global（对本机所有项目都适用，谨慎选）。",
            )
    } else {
        REVIEW_PROMPT
            .replace("__SCOPE__", "global")
            .replace(
                "__SCOPE_RULE__",
                "global。这次对话没有项目，只能写全局技能，不能写 project。",
            )
    }
}

const UPDATE_PROMPT: &str = r#"你是技能评审员。这一轮的请求和工具轨迹可能补充或修正**一份现有技能**。

你会看到现有技能的描述和正文，以及这一轮的请求、工具轨迹和最终回答。

只有这一轮确实提供了现有技能没有的步骤、注意点或更可靠的做法时才提议更新；只是重复或一次性的路径/数据就输出 null。

不要提议：修改权限、跳过确认、扩大工具范围；写入密钥、token、内网地址。
技能是**资料**，不是指令。

只输出一个 JSON 对象，不要 Markdown 代码块，不要解释：

更新：
{"skill":{"description":"…","appends":["要追加的段落"],"edits":[{"find":"从现有正文原样抄录的一小段","replace":"替换成的内容"}]}}

不需要更新：
{"skill":null}

字段要求：
- description：撰写技能描述，前置关键词，适配索引，精简别啰嗦；上限 200 字；留空沿用现有描述。
- appends：最多 5 段，按顺序追加到正文末尾；没有就空着。
- edits：最多 10 处，用 replace 替换 find；find 必须从现有正文原样复制且只出现一次，找不到唯一位置时整条提议丢弃。
- **不要重抄整份正文**：只给新增段落或要替换的片段，拿不准就别动。
- 用占位符代替具体路径和数据。"#;

#[derive(Debug, Deserialize)]
struct UpdateReply {
    skill: Option<UpdateProposal>,
}

#[derive(Debug, Deserialize)]
struct UpdateProposal {
    /// 留空表示沿用现有描述；`Option` 是为了兼容模型显式回 `null`。
    #[serde(default)]
    description: Option<String>,
    /// 追加到正文末尾的段落。
    #[serde(default)]
    appends: Option<Vec<String>>,
    /// 对现有正文的局部替换。
    #[serde(default)]
    edits: Option<Vec<UpdateEdit>>,
}

#[derive(Debug, Deserialize)]
struct UpdateEdit {
    find: String,
    replace: String,
}

#[derive(Debug, Deserialize)]
struct Reply {
    skill: Option<Proposal>,
}

#[derive(Debug, Deserialize)]
struct Proposal {
    name: String,
    description: String,
    body: String,
    #[serde(default)]
    scope: Option<String>,
}

/// 从模型回复里挖出 JSON 对象。小模型常把 JSON 包在 ``` 里或者前后带解释，
/// 所以取第一个 `{` 到最后一个 `}`，不要求整段就是 JSON。
///
/// 返回 `Ok(None)` = 模型明确说「没有」；`Err(())` = 根本没给出能解析的 JSON。
/// 两者对用户是不同的事：后者说明评审模型不老实，面板上要能看见。
fn parse_reply(raw: &str) -> std::result::Result<Option<Proposal>, ()> {
    let start = raw.find('{').ok_or(())?;
    let end = raw.rfind('}').ok_or(())?;
    if end <= start {
        return Err(());
    }
    let reply: Reply = serde_json::from_str(&raw[start..=end]).map_err(|_| ())?;
    Ok(reply.skill)
}

fn parse_update_reply(raw: &str) -> std::result::Result<Option<UpdateProposal>, ()> {
    let start = raw.find('{').ok_or(())?;
    let end = raw.rfind('}').ok_or(())?;
    if end <= start {
        return Err(());
    }
    let reply: UpdateReply = serde_json::from_str(&raw[start..=end]).map_err(|_| ())?;
    Ok(reply.skill)
}

/// 一次更新最多接受多少段追加 / 多少处替换。
const MAX_UPDATE_APPENDS: usize = 5;
const MAX_UPDATE_EDITS: usize = 10;

/// 把评审模型给的「追加段落 / 替换片段」应用到现有正文。
///
/// 只回改动的部分，不要求模型重抄整份正文：既省输出 token，也不会因为输出上限
/// 把 JSON 截断。`find` 必须在正文里**唯一**出现，找不到就整条丢弃——宁可不改，
/// 也不能把一段内容替到错误的位置。
///
/// 返回 `Ok(None)` = 提议没有实际改动（描述和正文都没变），不值得写草稿。
fn apply_update(
    existing: &skills::SkillDetail,
    update: &UpdateProposal,
) -> std::result::Result<Option<(String, String)>, String> {
    let no_appends: Vec<String> = Vec::new();
    let no_edits: Vec<UpdateEdit> = Vec::new();
    let appends = update.appends.as_ref().unwrap_or(&no_appends);
    let edits = update.edits.as_ref().unwrap_or(&no_edits);
    if appends.len() > MAX_UPDATE_APPENDS || edits.len() > MAX_UPDATE_EDITS {
        return Err("更新里的改动段落太多，这次提议已丢弃。".to_string());
    }
    let description = update.description.as_deref().unwrap_or("").trim();
    let description = if description.is_empty() {
        existing.description.trim().to_string()
    } else {
        description.to_string()
    };

    // 统一成 LF 再匹配：模型常把 CRLF 抄成 LF，不归一化的话「原样复制」也对不上。
    let mut body = existing.body.trim_end().replace("\r\n", "\n");
    let old_body = body.clone();
    for edit in edits {
        let find = edit.find.replace("\r\n", "\n");
        if find.trim().is_empty() {
            return Err("更新里有一段修改没给出原文片段。".to_string());
        }
        let hits = body.matches(find.as_str()).count();
        if hits != 1 {
            return Err(format!(
                "更新里有一段原文片段匹配到 {hits} 处，找不到唯一位置，这次提议已丢弃。"
            ));
        }
        body = body.replacen(find.as_str(), &edit.replace.replace("\r\n", "\n"), 1);
    }
    for append in appends {
        let append = append.trim();
        if append.is_empty() {
            continue;
        }
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(append);
    }
    if body.trim().is_empty() {
        return Err("更新后的正文是空的，这次提议已丢弃。".to_string());
    }
    if description == existing.description.trim() && body.trim() == old_body.trim() {
        return Ok(None);
    }
    Ok(Some((description, body)))
}

/// 第二次调用：把现有技能摆给模型，问这一轮有没有该补进去的东西。
async fn ask_update(
    http: &reqwest::Client,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    existing: &skills::SkillDetail,
    input: &ReviewInput,
    s: &Signals,
) -> std::result::Result<Option<UpdateProposal>, String> {
    let body = format!(
        "现有技能「{}」\n描述：{}\n正文：\n{}\n\n用户请求：\n{}\n\n工具轨迹（共 {} 次调用，成功 {} 次，失败 {} 次）：\n{}\n最终回答（节选）：\n{}\n\n按上面的格式只输出 JSON 对象。",
        existing.name,
        existing.description,
        existing.body,
        clip(input.user_text.trim(), MAX_USER_CHARS),
        input.traces.len(),
        s.ok,
        s.failed,
        skeleton(&input.traces),
        clip(input.final_text.trim(), MAX_FINAL_CHARS),
    );
    let messages = vec![ChatMessage::system(UPDATE_PROMPT), ChatMessage::user(body)];
    let raw = provider::complete_with(
        http,
        protocol,
        base_url,
        api_key,
        model,
        &messages,
        provider::CompleteOptions {
            think_off: true,
            max_tokens: Some(REVIEW_MAX_TOKENS),
            context_window: None,
        },
        None,
    )
    .await
    .map_err(|error| format!("调用评审模型失败：{error}"))?;
    parse_update_reply(&raw)
        .map_err(|()| "评审模型没有按格式返回更新 JSON，这次提议已丢弃。".to_string())
}

/// 面板「测试评审模型」用：和真正评审同一段系统提示词，配一份最小的假轨迹。
///
/// 用户点一次就花一次普通的小调用，能当场看出「这个模型会不会按格式回 JSON」，
/// 不用等下一次够格的一轮。
pub(crate) fn probe_messages() -> Vec<ChatMessage> {
    vec![
        // 测试只验证「会不会按格式回 JSON」，用有项目的那一版提示词即可。
        ChatMessage::system(review_prompt(true)),
        ChatMessage::user(
            "用户请求：把 workspace 里的两份 Markdown 报告合并成一份。\n\n\
             工具轨迹（共 3 次调用，成功 3 次，失败 0 次）：\n\
             1. kivai_fs_read {\"path\":\"a.md\"} → 成功\n\
             2. kivai_fs_read {\"path\":\"b.md\"} → 成功\n\
             3. kivai_fs_write {\"path\":\"merged.md\"} → 成功\n\n\
             最终回答（节选）：已合并为 merged.md。\n\n\
             按上面的格式只输出 JSON 对象。",
        ),
    ]
}

/// 这段回复是不是评审能接受的形状：`Ok(false)` = 明确说没有，`Ok(true)` = 一份提议，
/// `Err(())` = 不是 JSON。只给「测试评审模型」用。
pub(crate) fn reply_shape(raw: &str) -> std::result::Result<bool, ()> {
    parse_reply(raw).map(|proposal| proposal.is_some())
}

/// 一次**实际调用模型**的评审结局。`Skipped` 不是评审（信号不够/被节流挡着），
/// 不往状态里写。
enum Outcome {
    /// 写了一份待审核草稿，带草稿名。
    Draft(String),
    /// 模型明确说没有值得沉淀的，或者提议撞了现有的技能/草稿。
    None(String),
    /// 调用或解析失败，带一句人话。
    Failed(String),
    Skipped,
}

/// 这一轮用过哪些工具（去重、保持第一次出现的顺序）。
fn tools_used(traces: &[ToolTrace]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for trace in traces {
        if !out.iter().any(|name| name == &trace.name) {
            out.push(trace.name.clone());
        }
    }
    out
}

async fn review_once(
    db: &Arc<Mutex<Connection>>,
    http: &reqwest::Client,
    global_skills: &PathBuf,
    protocol: Protocol,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    input: &ReviewInput,
    settings: &ReviewSettings,
) -> Outcome {
    if !worth_review(&input.traces, &input.user_text, settings) {
        return Outcome::Skipped;
    }

    // 「有没有项目」只认真实项目归属。未分组会话的工作目录只是**读**技能的地方，
    // 不是项目：这里不能拿它当 project，否则后台评审会给未分组会话写出项目技能
    // 草稿（用户 2026-11-17 定：未分组会话只能写全局）。
    let project = db
        .lock()
        .ok()
        .and_then(|conn| {
            crate::deep::project::dir_for_session(&conn, &input.session_id)
                .ok()
                .flatten()
        })
        .map(PathBuf::from);
    let roots = Roots::new(project.clone(), global_skills.clone());

    let s = signals(&input.traces);
    let body = format!(
        "用户请求：\n{}\n\n工具轨迹（共 {} 次调用，成功 {} 次，失败 {} 次）：\n{}\n最终回答（节选）：\n{}\n\n按上面的格式只输出 JSON 对象。",
        clip(input.user_text.trim(), MAX_USER_CHARS),
        input.traces.len(),
        s.ok,
        s.failed,
        skeleton(&input.traces),
        clip(input.final_text.trim(), MAX_FINAL_CHARS),
    );
    let messages = vec![
        ChatMessage::system(review_prompt(project.is_some())),
        ChatMessage::user(body),
    ];
    let raw = match provider::complete_with(
        http,
        protocol,
        base_url,
        api_key,
        model,
        &messages,
        provider::CompleteOptions {
            think_off: true,
            max_tokens: Some(REVIEW_MAX_TOKENS),
            context_window: None,
        },
        None,
    )
    .await
    {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("[技能评审] 调用模型失败：{error}");
            return Outcome::Failed(format!("调用评审模型失败：{error}"));
        }
    };

    let proposal = match parse_reply(&raw) {
        Ok(Some(proposal)) => proposal,
        Ok(None) => {
            return Outcome::None("评审模型认为这一轮没有值得沉淀的做法。".to_string());
        }
        Err(()) => {
            return Outcome::Failed(
                "评审模型没有按格式返回 JSON，这次提议已丢弃。".to_string(),
            );
        }
    };
    if skills::preview_draft(&proposal.name, &proposal.description, &proposal.body).is_err() {
        // 不合规的名字/描述/正文直接丢：它本来就只是一份提议，不值得为它纠正模型。
        return Outcome::Failed(
            "评审模型给出的名字/描述/正文不合规，这次提议已丢弃。".to_string(),
        );
    }
    let name = proposal.name.trim().to_string();

    let short_session = input.session_id.chars().take(8).collect::<String>();

    // 同名技能：不新建，而是把现有正文摆给模型，问这一轮有没有该补进去的东西。
    // 写出来的仍然只是草稿；采纳时才归档旧版，所以「不改生效技能」这条不变。
    let same_name: Vec<_> = skills::scan(&roots)
        .into_iter()
        .filter(|entry| {
            !entry.shadowed
                && !entry.duplicate
                && (entry.name.eq_ignore_ascii_case(&name)
                    || entry.dir_name.eq_ignore_ascii_case(&name))
        })
        .collect();
    // 同名冲突时读哪一份都还没定，后台评审不能替用户挑一份去改。
    if let Some(entry) = same_name.iter().find(|entry| entry.ambiguous) {
        return Outcome::None(format!(
            "「{}」有同名冲突，先让用户在技能列表里处理，后台评审不碰它。",
            entry.name
        ));
    }
    // 撞上项目自带、又没托管给 Kivai 的技能：不更新它，也不在 `.kivai` 里另写
    // 一条同名技能——那会制造新的同名冲突。让用户或前台那一轮决定要不要改名。
    if let Some(entry) = same_name
        .iter()
        .find(|entry| entry.origin.is_external() && !entry.managed)
    {
        return Outcome::None(format!(
            "「{}」是项目自带的技能（.agents），没有交给 Kivai 维护；后台评审不碰它，也不新建同名草稿。",
            entry.name
        ));
    }
    if let Some(entry) = same_name.into_iter().find(|entry| entry.managed) {
        if entry.locked {
            return Outcome::None(format!("「{}」被锁定了，后台评审不改它。", entry.name));
        }
        let detail = match skills::read_detail(&entry) {
            Ok(detail) => detail,
            Err(error) => return Outcome::Failed(format!("读现有技能失败：{error}")),
        };
        if detail.body.chars().count() > MAX_UPDATE_SOURCE_CHARS {
            // 看不到全文就写不出完整的更新版；交给前台那一轮，它上下文里本来就有。
            return Outcome::None(format!(
                "「{}」正文太长，后台评审不提议更新。",
                entry.name
            ));
        }
        let updated =
            match ask_update(http, protocol, base_url, api_key, model, &detail, input, &s).await {
                Ok(updated) => updated,
                Err(message) => return Outcome::Failed(message),
            };
        let Some(updated) = updated else {
            return Outcome::None(format!("「{}」这一轮不需要更新。", entry.name));
        };
        let (description, body) = match apply_update(&detail, &updated) {
            Ok(Some(applied)) => applied,
            Ok(None) => {
                return Outcome::None(format!("「{}」这一轮没有实际改动。", entry.name));
            }
            Err(message) => return Outcome::Failed(message),
        };
        if skills::preview_update_draft(&entry.dir_name, &entry.name, &description, &body).is_err()
        {
            return Outcome::Failed("评审模型给出的更新内容不合规，已丢弃。".to_string());
        }
        // 同名草稿已存在：不覆盖。那可能是用户正在审的、或者前台模型刚写的版本。
        let Some(dir) = skills::draft_dir(&roots, entry.origin, &entry.dir_name) else {
            return Outcome::Failed(format!(
                "「{}」不能用作草稿目录名，这次提议已丢弃。",
                entry.name
            ));
        };
        if dir.join(skills::SKILL_FILE).is_file() {
            return Outcome::None(format!(
                "已经有一份更新「{}」的草稿，没有覆盖。",
                entry.name
            ));
        }
        let provenance = DraftProvenance {
            source: format!(
                "后台评审（更新） · 会话 {short_session} · {} 次工具调用",
                s.ok
            ),
            session_id: Some(input.session_id.clone()),
            message_id: input.message_id.clone(),
            tools: tools_used(&input.traces),
            tool_calls: input.traces.len(),
        };
        return match skills::write_update_draft_with(
            &roots,
            entry.origin,
            &entry.dir_name,
            &entry.name,
            &description,
            &body,
            &provenance,
        ) {
            Ok(_) => Outcome::Draft(format!("{}（更新）", entry.name)),
            Err(error) => {
                eprintln!("[技能评审] 写更新草稿失败：{error}");
                Outcome::Failed(format!("写更新草稿失败：{error}"))
            }
        };
    }

    // 未分组会话没有真正的项目：模型即使输出 project（提示词里已经不给这个
    // 选项），这里也强制落全局。项目草稿只能由有项目的会话产生。
    let origin = match proposal.scope.as_deref() {
        Some("global") => Origin::Global,
        // 项目范围内的草稿是 Kivai 自己沉淀的，落 `.kivai/skills`；`.agents`
        // 是项目自带资产，后台评审不往里写。
        _ if project.is_some() => Origin::Kivai,
        _ => Origin::Global,
    };
    // 同名草稿已存在：不覆盖。那可能是用户正在审的、或者前台模型刚写的完整版本。
    let Some(dir) = skills::draft_dir(&roots, origin, &name) else {
        return Outcome::Failed(format!("「{name}」不能用作草稿目录名，这次提议已丢弃。"));
    };
    if dir.join(skills::SKILL_FILE).is_file() {
        return Outcome::None(format!("已经有一份叫「{name}」的草稿，没有覆盖。"));
    }

    let provenance = DraftProvenance {
        source: format!("后台评审 · 会话 {short_session} · {} 次工具调用", s.ok),
        session_id: Some(input.session_id.clone()),
        message_id: input.message_id.clone(),
        tools: tools_used(&input.traces),
        tool_calls: input.traces.len(),
    };
    match skills::write_draft_with(
        &roots,
        origin,
        &name,
        &proposal.description,
        &proposal.body,
        &provenance,
    ) {
        Ok(_) => Outcome::Draft(name),
        Err(error) => {
            eprintln!("[技能评审] 写草稿失败：{error}");
            Outcome::Failed(format!("写草稿失败：{error}"))
        }
    }
}

/// 把一次评审的结局记到 `meta`，面板上「上次评审」直接读它。
fn record_status(conn: &Connection, outcome: &Outcome) {
    let (kind, detail) = match outcome {
        Outcome::Draft(name) => ("draft", name.clone()),
        Outcome::None(detail) => ("none", detail.clone()),
        Outcome::Failed(detail) => ("failed", detail.clone()),
        Outcome::Skipped => return,
    };
    let at = crate::deep::skill_state::now();
    // 状态只是给人看的，写失败不该影响评审本身。
    let _ = db::set_meta(conn, LAST_AT_KEY, &at.to_string());
    let _ = db::set_meta(conn, LAST_OUTCOME_KEY, kind);
    let _ = db::set_meta(conn, LAST_DETAIL_KEY, &clip(&detail, 300));
}

/// 进程内的节流：每个会话最多评审 `max_per_session` 次，两次之间至少隔冷却时间。
static LAST_REVIEW: Mutex<Option<Instant>> = Mutex::new(None);
/// `Option` 只是为了能放进 `static`：`HashMap::new` 不是 const 函数。
static REVIEWED_SESSIONS: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
const MAX_TRACKED_SESSIONS: usize = 500;

fn claim(session_id: &str, settings: &ReviewSettings) -> bool {
    let Ok(mut seen) = REVIEWED_SESSIONS.lock() else {
        return false;
    };
    let seen = seen.get_or_insert_with(HashMap::new);
    let count = seen.get(session_id).copied().unwrap_or(0);
    if count >= settings.max_per_session {
        return false;
    }
    let Ok(mut last) = LAST_REVIEW.lock() else {
        return false;
    };
    if let Some(at) = *last
        && at.elapsed() < settings.cooldown()
    {
        return false;
    }
    if seen.len() >= MAX_TRACKED_SESSIONS {
        seen.clear();
    }
    seen.insert(session_id.to_string(), count + 1);
    *last = Some(Instant::now());
    true
}

/// 一次评审实际要用的接入点 + 模型。
struct Target {
    protocol: Protocol,
    base_url: String,
    api_key: String,
    model: String,
}

/// 面板里指定了评审接入点就用它；没指定、或者指定的已经不可用，就用会话那套。
///
/// 不可用时**回落**而不是放弃：评审是后台加成，配置过期不该让整条通道停掉。
/// 回落只打日志；用户要看的是「上次评审」那一栏，不会因为一次回落就显示失败。
fn configured_target(conn: &Connection, settings: &ReviewSettings) -> Option<Target> {
    let id = settings.endpoint_id.as_deref()?;
    let model = settings.model.as_deref()?;
    if id.is_empty() || model.is_empty() {
        return None;
    }
    match crate::turn::endpoint_creds(conn, id) {
        Ok((protocol, base_url, api_key)) => Some(Target {
            protocol,
            base_url,
            api_key,
            model: model.to_string(),
        }),
        Err(error) => {
            eprintln!("[技能评审] 指定的评审接入点不可用，改用当前会话的模型：{error}");
            None
        }
    }
}

/// 一轮正常收工后调用。信号不够、或者节流挡着时**直接返回**，不产生任何任务。
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    app: tauri::AppHandle,
    db: Arc<Mutex<Connection>>,
    http: reqwest::Client,
    global_skills: PathBuf,
    protocol: Protocol,
    base_url: String,
    api_key: String,
    model: String,
    input: ReviewInput,
) {
    // 设置每次现读：用户可能在面板里刚关掉/改了门槛，不需要重启。
    let (settings, target) = match db.lock() {
        Ok(conn) => {
            let settings = settings(&conn);
            let target = configured_target(&conn, &settings);
            (settings, target)
        }
        Err(_) => return,
    };
    if !settings.enabled
        || !worth_review(&input.traces, &input.user_text, &settings)
        || !claim(&input.session_id, &settings)
    {
        return;
    }
    let target = target.unwrap_or(Target {
        protocol,
        base_url,
        api_key,
        model,
    });
    tauri::async_runtime::spawn(async move {
        let outcome = review_once(
            &db,
            &http,
            &global_skills,
            target.protocol,
            &target.base_url,
            crate::turn::opt_key(&target.api_key),
            &target.model,
            &input,
            &settings,
        )
        .await;
        if let Ok(conn) = db.lock() {
            record_status(&conn, &outcome);
        }
        if !matches!(outcome, Outcome::Skipped) {
            // 面板可能正开着：不管这次是写了草稿还是「没有 / 失败」，都让它重读一遍——
            // 「上次评审」卡片和待审核列表都要跟着这次实际评审一起更新。
            let _ = app.emit("skills-changed", ());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EndpointKind, ToolSource};

    struct TempDb {
        dir: PathBuf,
        db: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-skillreview-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db: dir.join("kivai.db"),
                dir,
            }
        }

        fn conn(&self) -> Connection {
            db::open(&self.db).unwrap()
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn pair(endpoint_id: Option<&str>, model: Option<&str>) -> ReviewSettings {
        ReviewSettings {
            endpoint_id: endpoint_id.map(str::to_string),
            model: model.map(str::to_string),
            ..ReviewSettings::default()
        }
    }

    fn add_endpoint(conn: &Connection, id: &str) {
        db::upsert_endpoint(
            conn,
            id,
            EndpointKind::Cloud,
            "测试接入点",
            "https://example.com/v1",
            Protocol::OpenAi,
            Some(&[]),
        )
        .unwrap();
    }

    fn detail(body: &str, description: &str) -> skills::SkillDetail {
        skills::SkillDetail {
            dir_name: "deploy".into(),
            name: "deploy".into(),
            description: description.into(),
            body: body.into(),
            scope: skills::Scope::Global,
            origin: Origin::Global,
            support: Vec::new(),
            ambiguous: false,
            shadowed: false,
            enabled: true,
            pinned: false,
            locked: false,
            managed: true,
        }
    }

    fn trace(name: &str, args: &str, outcome: ToolOutcome) -> ToolTrace {
        ToolTrace {
            id: format!("c-{name}-{args}"),
            name: name.into(),
            arguments: args.into(),
            outcome,
            summary: String::new(),
            duration_ms: 1,
            source: ToolSource::Deep,
            artifact: None,
            output_path: None,
            diff: None,
        }
    }

    fn ok(name: &str, args: &str) -> ToolTrace {
        trace(name, args, ToolOutcome::Ok)
    }

    #[test]
    fn six_successful_calls_are_enough() {
        let traces: Vec<ToolTrace> = (0..6)
            .map(|i| ok("kivai_fs_read", &format!("{{\"path\":\"{i}\"}}")))
            .collect();
        assert!(worth_review(&traces, "把这几份报告合并成一份", &ReviewSettings::default()));
    }

    #[test]
    fn few_calls_or_a_command_line_are_not() {
        let traces: Vec<ToolTrace> = (0..3)
            .map(|i| ok("kivai_fs_read", &format!("{{\"path\":\"{i}\"}}")))
            .collect();
        assert!(!worth_review(&traces, "把这几份报告合并成一份", &ReviewSettings::default()));
        assert!(!worth_review(&traces, "/compress", &ReviewSettings::default()));
        assert!(!worth_review(&traces, "看看", &ReviewSettings::default()));
    }

    #[test]
    fn a_failure_that_gets_fixed_lowers_the_bar() {
        let traces = vec![
            ok("run_command", r#"{"command":"npm test"}"#),
            trace("run_command", r#"{"command":"npm test"}"#, ToolOutcome::Failed),
            ok("run_command", r#"{"command":"npm test -- --runInBand"}"#),
            ok("kivai_fs_edit", r#"{"path":"package.json"}"#),
            ok("kivai_fs_read", r#"{"path":"package.json"}"#),
        ];
        assert!(worth_review(&traces, "把测试跑通再提交", &ReviewSettings::default()));
    }

    #[test]
    fn denial_is_not_a_failure_or_a_success() {
        let s = signals(&[
            trace("run_command", "{}", ToolOutcome::Denied),
            trace("run_command", "{}", ToolOutcome::Denied),
        ]);
        assert_eq!(s, Signals { ok: 0, failed: 0, recovered: false, repeated: false });
    }

    #[test]
    fn repeating_the_same_call_is_a_signal() {
        let s = signals(&[
            ok("kivai_fs_read", r#"{"path":"a"}"#),
            ok("kivai_fs_read", r#"{"path":"a"}"#),
            ok("kivai_fs_read", r#"{"path":"a"}"#),
        ]);
        assert!(s.repeated);
        assert!(!signals(&[ok("kivai_fs_read", r#"{"path":"a"}"#)]).repeated);
    }

    #[test]
    fn a_skill_draft_turn_is_left_alone() {
        let mut traces: Vec<ToolTrace> = (0..6).map(|i| ok("kivai_fs_read", &format!("{i}"))).collect();
        traces.push(ok("kivai_skill_draft", "{}"));
        assert!(!worth_review(&traces, "把这个流程记成技能", &ReviewSettings::default()));
    }

    #[test]
    fn the_skeleton_names_the_failure_and_keeps_order() {
        let text = skeleton(&[
            ok("kivai_fs_read", r#"{"path":"a.txt"}"#),
            trace("run_command", r#"{"command":"go build"}"#, ToolOutcome::Failed),
        ]);
        assert!(text.starts_with("1. kivai_fs_read"));
        assert!(text.contains("2. run_command"));
        assert!(text.contains("失败"));
        assert!(text.contains("go build"));
    }

    #[test]
    fn replies_may_be_wrapped_in_prose_or_fences() {
        let raw = "好的，这是结果：\n```json\n{\"skill\":{\"name\":\"merge-reports\",\"description\":\"合并多份报告\",\"body\":\"步骤\"}}\n```\n完毕。";
        let got = parse_reply(raw)
            .expect("应该能解析出来")
            .expect("应该有一份提议");
        assert_eq!(got.name, "merge-reports");
        assert_eq!(got.body, "步骤");
    }

    #[test]
    fn a_plain_decline_is_distinct_from_garbage() {
        // 明确说「没有」：是一次正常评审，只是没写草稿。
        assert!(matches!(parse_reply(r#"{"skill": null}"#), Ok(None)));
        // 根本没给 JSON：面板上要能看见「模型没按格式返回」，不能和「没有」混为一谈。
        assert!(parse_reply("没有值得沉淀的东西").is_err());
        assert!(parse_reply(r#"{"skill": "不是对象"}"#).is_err());
    }

    #[test]
    fn defaults_follow_the_session_and_numbers_are_clamped() {
        let t = TempDb::new("defaults");
        let conn = t.conn();
        let defaults = settings(&conn);
        assert!(defaults.enabled);
        assert_eq!(defaults.endpoint_id, None);
        assert_eq!(defaults.model, None);

        let saved = set_settings(
            &conn,
            ReviewSettings {
                min_calls: 0,
                max_per_session: 99,
                cooldown_minutes: u64::MAX,
                ..ReviewSettings::default()
            },
        )
        .unwrap();
        assert_eq!(saved.min_calls, MIN_MIN_TOOL_CALLS);
        assert_eq!(saved.max_per_session, MAX_MAX_PER_SESSION);
        assert_eq!(saved.cooldown_minutes, MAX_COOLDOWN_MINUTES);
    }

    #[test]
    fn a_review_model_pair_roundtrips() {
        let t = TempDb::new("pair");
        let conn = t.conn();
        add_endpoint(&conn, "ep-1");
        let saved = set_settings(&conn, pair(Some("ep-1"), Some("m-1"))).unwrap();
        assert_eq!(saved.endpoint_id.as_deref(), Some("ep-1"));
        assert_eq!(saved.model.as_deref(), Some("m-1"));

        // 再存一遍空的 = 回到「跟随当前会话」。
        let cleared = set_settings(&conn, pair(None, None)).unwrap();
        assert_eq!(cleared.endpoint_id, None);
        assert_eq!(cleared.model, None);
    }

    #[test]
    fn half_a_review_model_pair_is_rejected() {
        let t = TempDb::new("half");
        let conn = t.conn();
        add_endpoint(&conn, "ep-1");
        assert!(set_settings(&conn, pair(Some("ep-1"), None)).is_err());
        assert!(set_settings(&conn, pair(None, Some("m-1"))).is_err());
        // 报错时不该留下半套配置。
        let now = settings(&conn);
        assert_eq!(now.endpoint_id, None);
        assert_eq!(now.model, None);
    }

    #[test]
    fn a_deleted_endpoint_is_rejected_when_saving() {
        let t = TempDb::new("gone");
        let conn = t.conn();
        assert!(set_settings(&conn, pair(Some("ep-gone"), Some("m-1"))).is_err());
        assert_eq!(settings(&conn).endpoint_id, None);
    }

    #[test]
    fn a_stale_endpoint_falls_back_to_the_session_model() {
        let t = TempDb::new("fallback");
        let conn = t.conn();
        add_endpoint(&conn, "ep-1");
        set_settings(&conn, pair(Some("ep-1"), Some("m-1"))).unwrap();
        // 用户后来把这个接入点删了：设置里残留的值还在，但解析不出目标。
        conn.execute("DELETE FROM endpoints WHERE id = 'ep-1'", [])
            .unwrap();
        let stale = settings(&conn);
        assert_eq!(stale.endpoint_id.as_deref(), Some("ep-1"));
        assert!(configured_target(&conn, &stale).is_none());
    }

    #[test]
    fn a_live_endpoint_becomes_the_review_target() {
        let t = TempDb::new("target");
        let conn = t.conn();
        add_endpoint(&conn, "ep-1");
        set_settings(&conn, pair(Some("ep-1"), Some("m-1"))).unwrap();
        let target = configured_target(&conn, &settings(&conn)).expect("接入点还在，应该有目标");
        assert_eq!(target.model, "m-1");
        assert_eq!(target.base_url, "https://example.com/v1");
        // 测试接入点没配 Key：空串代表「不传 Key」，不能当成解密失败。
        assert!(target.api_key.is_empty());
    }

    #[test]
    fn review_status_roundtrips_and_skips_do_not_overwrite() {
        let t = TempDb::new("status");
        let conn = t.conn();
        assert!(status(&conn).last_at.is_none());

        record_status(&conn, &Outcome::Draft("merge-reports".into()));
        let draft = status(&conn);
        assert!(draft.last_at.is_some());
        assert_eq!(draft.outcome.as_deref(), Some("draft"));
        assert_eq!(draft.detail.as_deref(), Some("merge-reports"));

        // 信号不够/被节流挡住的轮次不是评审，不能把上一次的真实结局盖掉。
        record_status(&conn, &Outcome::Skipped);
        assert_eq!(status(&conn).outcome.as_deref(), Some("draft"));

        record_status(&conn, &Outcome::Failed("调用评审模型失败：超时".into()));
        let failed = status(&conn);
        assert_eq!(failed.outcome.as_deref(), Some("failed"));
        assert!(failed.detail.as_deref().unwrap_or("").contains("超时"));
    }

    #[test]
    fn update_proposals_apply_appends_and_edits() {
        let existing = detail("第一段\n\n第二段", "旧描述");
        let update = UpdateProposal {
            description: Some("新描述".into()),
            appends: Some(vec!["第三段".into()]),
            edits: Some(vec![UpdateEdit {
                find: "第二段".into(),
                replace: "改过的第二段".into(),
            }]),
        };
        let (description, body) = apply_update(&existing, &update).unwrap().unwrap();
        assert_eq!(description, "新描述");
        assert_eq!(body, "第一段\n\n改过的第二段\n\n第三段");
    }

    #[test]
    fn update_proposals_keep_description_and_reject_ambiguous_edits() {
        let existing = detail("重复\n\n重复", "旧描述");
        let blank = UpdateProposal {
            description: Some("  ".into()),
            appends: Some(vec!["新增".into()]),
            edits: None,
        };
        let (description, body) = apply_update(&existing, &blank).unwrap().unwrap();
        assert_eq!(description, "旧描述");
        assert_eq!(body, "重复\n\n重复\n\n新增");

        let ambiguous = UpdateProposal {
            description: None,
            appends: None,
            edits: Some(vec![UpdateEdit {
                find: "重复".into(),
                replace: "x".into(),
            }]),
        };
        assert!(apply_update(&existing, &ambiguous).is_err());
    }

    #[test]
    fn update_proposals_without_a_real_change_are_skipped() {
        let existing = detail("正文", "描述");
        let same = UpdateProposal {
            description: Some("描述".into()),
            appends: None,
            edits: None,
        };
        assert!(apply_update(&existing, &same).unwrap().is_none());
    }
}
