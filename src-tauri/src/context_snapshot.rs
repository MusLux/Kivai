//! 会话级记忆快照与追加更新。
//!
//! 深度路径的常驻事实/日常记忆以前每轮都作为请求尾部的 system 消息重发；历史一长，
//! 这一段就永远是新的字节，按未命中计费。这里把稳定内容冻结进 system 头部的快照，
//! 之后的变化以 user 角色的「上下文更新」追加到历史里固定锚点之后：
//!
//! - 头部快照在一个缓存周期内逐字不变；
//! - 更新只往后追加，不动已有历史字节；
//! - 压缩、清空、删除会话、历史硬裁剪时一起重置，下一次重新建基线。
//!
//! 用 user 而不是 system 消息：Anthropic 适配器会把所有 system 消息抽到顶层
//! `system`，位置会跑掉；user 消息在各协议里都留在原来的位置。

use crate::db::{self, ContextAppend};
use crate::domain::{ChatMessage, Memory};
use crate::error::Result;
use crate::memory;
use crate::tool_replay;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// 记忆变化追加消息的开头。`run_plain` 靠它识别并摘掉不属于用户说的消息。
pub(crate) const UPDATE_HEADER: &str = "（以下是 Kivai 自动追加的上下文更新，不是用户新说的话。它更新了更早的记忆快照；冲突时以本段为准。）";

/// 一次性回放说明追加消息的开头。
const REPLAY_HEADER: &str =
    "（以下是 Kivai 自动追加的工具回放说明，不是用户新说的话。）";

/// 稳定分段（项目记忆 / git 快照 / 历史省略说明 / 旧工具元数据）变化追加消息的
/// 开头。和记忆更新分开一个头，方便 `is_append_content` 一并识别。
pub(crate) const SECTION_UPDATE_HEADER: &str =
    "（以下是 Kivai 自动追加的上下文更新，不是用户新说的话。它更新了更早的上下文快照；冲突时以本段为准。）";

/// 单条追加消息尽量不超过这么多字符（按字符不是字节，中文为主）。
const MAX_UPDATE_MESSAGE_CHARS: usize = 2400;

/// 更新里引用旧内容时的截断上限：旧内容只为让模型认出说的是哪条，新内容才要完整。
const UPDATE_OLD_QUOTE_MAX_CHARS: usize = 200;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MemoryEntry {
    pub id: String,
    /// `deep` / `daily`
    pub tier: String,
    pub corrected: bool,
    /// 已经渲染好的 `- xxx` 行（含「用户更正过」标记）。
    pub line: String,
}

impl MemoryEntry {
    fn from_memory(m: &Memory) -> Self {
        Self {
            id: m.id.clone(),
            tier: m.tier.as_db().to_string(),
            corrected: m.corrected,
            line: memory::prompt_line(m),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct MemorySnapshot {
    /// 冻结进 system 头的版本；除了重置不改变。
    base: Vec<MemoryEntry>,
    /// 模型当前已经知道的版本：`base` + 已经追加过的更新。
    seen: Vec<MemoryEntry>,
}

struct CurrentMemory {
    /// 这一轮会真正注入的条目（事实在前、日常在后）。
    visible: Vec<MemoryEntry>,
    /// 仍然活跃的全部条目，用来区分「删了/改了」和「只是超出注入配额」。
    all: HashMap<String, MemoryEntry>,
}

fn current_memory(conn: &Connection, include_facts: bool) -> CurrentMemory {
    let selection = memory::snapshot_selection(conn, include_facts);
    let visible: Vec<MemoryEntry> = selection
        .facts_selected
        .iter()
        .chain(selection.daily_selected.iter())
        .map(MemoryEntry::from_memory)
        .collect();
    let mut all = HashMap::new();
    for m in selection
        .facts_all
        .iter()
        .chain(selection.daily_all.iter())
    {
        let entry = MemoryEntry::from_memory(m);
        all.insert(entry.id.clone(), entry);
    }
    CurrentMemory { visible, all }
}

#[derive(Clone, Debug)]
enum MemoryAction {
    Add(MemoryEntry),
    Update { old: MemoryEntry, new: MemoryEntry },
    Remove(MemoryEntry),
}

struct MemoryDiff {
    actions: Vec<MemoryAction>,
    next_seen: Vec<MemoryEntry>,
}

/// 用 `seen` 对当前状态做 diff。
///
/// 只有「当前活跃」的条目才拿来比较：仍活跃但被注入配额挤出去的旧条目继续留在
/// 头部快照里，不宣布失效；真被删掉/改掉的才会产生更新。
fn diff_memory(snapshot: &MemorySnapshot, current: &CurrentMemory) -> MemoryDiff {
    let mut actions = Vec::new();
    let mut next_seen = Vec::new();
    for old in &snapshot.seen {
        match current.all.get(&old.id) {
            Some(now) => {
                if now.tier != old.tier || now.corrected != old.corrected || now.line != old.line {
                    actions.push(MemoryAction::Update {
                        old: old.clone(),
                        new: now.clone(),
                    });
                    next_seen.push(now.clone());
                } else {
                    next_seen.push(old.clone());
                }
            }
            None => actions.push(MemoryAction::Remove(old.clone())),
        }
    }

    let seen_ids: HashSet<&str> = snapshot.seen.iter().map(|e| e.id.as_str()).collect();
    for item in &current.visible {
        if seen_ids.contains(item.id.as_str()) {
            continue;
        }
        if next_seen.iter().any(|e| e.id == item.id) {
            continue;
        }
        actions.push(MemoryAction::Add(item.clone()));
        next_seen.push(item.clone());
    }

    MemoryDiff { actions, next_seen }
}

fn tier_label(tier: &str) -> &'static str {
    if tier == "deep" {
        "长期事实"
    } else {
        "最近了解"
    }
}

fn body(line: &str) -> &str {
    line.strip_prefix("- ").unwrap_or(line)
}

/// 更新行里新内容不带「用户更正过」前缀：是否更正由行尾那句说明单独交代，
/// 免得同一句提醒连着出现两遍。
fn clean_body(line: &str) -> &str {
    body(line)
        .strip_prefix("【用户更正过】 ")
        .unwrap_or_else(|| body(line))
}

fn truncate_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn render_action(action: &MemoryAction) -> String {
    match action {
        MemoryAction::Add(e) => {
            let mut s = format!("- 新增（{}）：{}", tier_label(&e.tier), clean_body(&e.line));
            if e.corrected {
                s.push_str("（用户亲口更正过，优先于其他说法）");
            }
            s
        }
        MemoryAction::Update { old, new } => {
            let old_body = truncate_chars(body(&old.line), UPDATE_OLD_QUOTE_MAX_CHARS);
            let new_body = clean_body(&new.line);
            let mut s = if old.tier != new.tier {
                format!(
                    "- 更正（{} → {}）：旧「{}」→ 现在「{}」",
                    tier_label(&old.tier),
                    tier_label(&new.tier),
                    old_body,
                    new_body
                )
            } else {
                format!(
                    "- 更正（{}）：旧「{}」→ 现在「{}」",
                    tier_label(&new.tier),
                    old_body,
                    new_body
                )
            };
            if new.corrected {
                s.push_str("（用户亲口更正过，优先于其他说法）");
            }
            s
        }
        MemoryAction::Remove(e) => format!(
            "- 不再保留（{}）：{}（不要继续当作当前记忆使用）",
            tier_label(&e.tier),
            truncate_chars(body(&e.line), UPDATE_OLD_QUOTE_MAX_CHARS)
        ),
    }
}

fn render_update_messages(actions: &[MemoryAction]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for action in actions {
        let line = render_action(action);
        if cur.is_empty() {
            cur.push_str(UPDATE_HEADER);
            cur_len = UPDATE_HEADER.chars().count();
        }
        let add_len = line.chars().count() + 1;
        if cur_len > UPDATE_HEADER.chars().count()
            && cur_len + add_len > MAX_UPDATE_MESSAGE_CHARS
        {
            out.push(std::mem::take(&mut cur));
            cur.push_str(UPDATE_HEADER);
            cur_len = UPDATE_HEADER.chars().count();
        }
        cur.push('\n');
        cur.push_str(&line);
        cur_len += add_len;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 渲染冻结进 system 头的记忆快照。没有条目时返回空串（不占段）。
pub(crate) fn render_head_snapshot(base: &[MemoryEntry]) -> String {
    if base.is_empty() {
        return String::new();
    }
    let facts: Vec<&MemoryEntry> = base.iter().filter(|e| e.tier == "deep").collect();
    let daily: Vec<&MemoryEntry> = base.iter().filter(|e| e.tier != "deep").collect();
    let mut out = String::new();
    if !facts.is_empty() {
        out.push_str("\n\n关于这位用户，你早就知道这些（不要刻意复述）：\n");
        out.push_str(
            &facts
                .iter()
                .map(|e| e.line.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if !daily.is_empty() {
        out.push_str("\n\n最近还了解到（可能已经过时，和上面冲突时以上面为准）：\n");
        out.push_str(
            &daily
                .iter()
                .map(|e| e.line.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if base.iter().any(|e| e.corrected) {
        out.push_str(
            "\n\n标着「用户更正过」的是用户亲口纠正过的说法：它和别的任何条目冲突时，都以它为准。",
        );
    }
    out.push_str(
        "\n\n以上是会话开始时冻结的记忆快照；之后的变化会作为「上下文更新」追加在对话里，冲突时以更晚的更新为准。",
    );
    out
}

/// 一次性回放说明的追加内容。
pub(crate) fn replay_note_content() -> String {
    format!("{REPLAY_HEADER}\n{}\n", tool_replay::NOTE.trim())
}

/// 这条消息是不是 Kivai 自动追加的上下文更新（基础路径回退时据此清掉）。
pub(crate) fn is_append_content(content: &str) -> bool {
    content.starts_with(UPDATE_HEADER)
        || content.starts_with(REPLAY_HEADER)
        || content.starts_with(SECTION_UPDATE_HEADER)
}

pub(crate) fn append_to_message(row: &ContextAppend) -> ChatMessage {
    ChatMessage::user(row.content.clone())
}

fn parse_snapshot(base_json: &str, seen_json: &str) -> Option<MemorySnapshot> {
    let base = serde_json::from_str(base_json).ok()?;
    let seen = serde_json::from_str(seen_json).ok()?;
    Some(MemorySnapshot { base, seen })
}

fn save_snapshot(
    conn: &Connection,
    session_id: &str,
    snapshot: &MemorySnapshot,
) -> Result<()> {
    let base_json = serde_json::to_string(&snapshot.base)?;
    let seen_json = serde_json::to_string(&snapshot.seen)?;
    db::upsert_memory_snapshot(conn, session_id, &base_json, &seen_json)
}

fn fresh_snapshot(current: &CurrentMemory) -> MemorySnapshot {
    MemorySnapshot {
        base: current.visible.clone(),
        seen: current.visible.clone(),
    }
}

pub(crate) struct PreparedMemorySnapshot {
    pub head: String,
}

/// 这一轮深度对话开始前准备头部快照，并把相对上一轮的变化追加成历史消息。
///
/// `anchor` 是这条追加消息前面的历史消息 id；没有可锚定的历史时只能重建基线。
pub(crate) fn prepare_for_turn(
    conn: &Connection,
    session_id: &str,
    include_facts: bool,
    anchor: Option<&str>,
) -> Result<PreparedMemorySnapshot> {
    let current = current_memory(conn, include_facts);
    let stored = db::get_memory_snapshot(conn, session_id)?;
    let existing = stored
        .as_ref()
        .and_then(|(base, seen)| parse_snapshot(base, seen));

    let mut snapshot = match existing {
        Some(snapshot) => snapshot,
        None => {
            if stored.is_some() {
                // 旧 JSON 坏了：连同可能对不上的追加行一起丢掉，按当前状态重建。
                db::reset_context_snapshot(conn, session_id)?;
            }
            let fresh = fresh_snapshot(&current);
            save_snapshot(conn, session_id, &fresh)?;
            return Ok(PreparedMemorySnapshot {
                head: render_head_snapshot(&fresh.base),
            });
        }
    };

    let diff = diff_memory(&snapshot, &current);
    if !diff.actions.is_empty() {
        if let Some(anchor) = anchor.filter(|id| !id.is_empty()) {
            let rendered = render_update_messages(&diff.actions);
            let mut seq = db::max_context_append_seq(conn, session_id)?;
            let now = db::now_ms();
            for content in rendered {
                seq += 1;
                let row = ContextAppend {
                    id: db::new_id(),
                    session_id: session_id.to_string(),
                    anchor_message_id: anchor.to_string(),
                    seq,
                    kind: "memory".to_string(),
                    content,
                    created_at: now,
                };
                db::insert_context_append(conn, &row)?;
            }
            snapshot.seen = diff.next_seen;
            save_snapshot(conn, session_id, &snapshot)?;
        } else {
            // 没有锚点可放追加消息（历史为空或全在水位线之前）：只能重建基线。
            let fresh = fresh_snapshot(&current);
            db::reset_context_snapshot(conn, session_id)?;
            save_snapshot(conn, session_id, &fresh)?;
            snapshot = fresh;
        }
    }

    Ok(PreparedMemorySnapshot {
        head: render_head_snapshot(&snapshot.base),
    })
}

/// 历史被硬裁剪后当场重建快照：清掉旧快照和追加行，用当前可见记忆重做基线。
///
/// 返回新的头部段正文，调用方要替换 system 里的 `MemorySnapshot`。
pub(crate) fn rebase(conn: &Connection, session_id: &str) -> Result<String> {
    let include_facts = memory::long_term_is_live(conn);
    let current = current_memory(conn, include_facts);
    let fresh = fresh_snapshot(&current);
    db::reset_context_snapshot(conn, session_id)?;
    save_snapshot(conn, session_id, &fresh)?;
    Ok(render_head_snapshot(&fresh.base))
}

// ─────────────────── 稳定分段快照（项目记忆 / git / 历史说明 / 元数据） ───────────────────

fn section_label(kind: &str) -> &'static str {
    match kind {
        "project_memory" => "项目记忆",
        "git_context" => "Git 快照",
        "environment" => "运行环境",
        "history_note" => "历史省略说明",
        "legacy_tools" => "更早的工具调用元数据",
        _ => "上下文",
    }
}

fn split_by_chars(s: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(64);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut len = 0usize;
    for ch in s.chars() {
        if len >= max_chars {
            out.push(std::mem::take(&mut cur));
            len = 0;
        }
        cur.push(ch);
        len += 1;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 一个稳定分段变化时写入历史的追加消息。空内容写成一条「已清空」，避免模型
/// 继续依赖 system 头里冻结的旧基线。
fn render_section_update_messages(kind: &str, current: &str) -> Vec<String> {
    let label = section_label(kind);
    let body = current.trim();
    if body.is_empty() {
        return vec![format!(
            "{SECTION_UPDATE_HEADER}\n【{label}】这部分已清空，不要继续沿用更早的「{label}」快照。"
        )];
    }
    // 给每条消息的头和固定说明留出空间，正文按字符切块（中文为主）。
    let budget = MAX_UPDATE_MESSAGE_CHARS
        .saturating_sub(SECTION_UPDATE_HEADER.chars().count() + 120)
        .max(200);
    let chunks = split_by_chars(body, budget);
    let total = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| {
            let part = if total > 1 {
                format!("（{}/{}）", i + 1, total)
            } else {
                String::new()
            };
            format!(
                "{SECTION_UPDATE_HEADER}\n【{label}{part}】以下是最新内容（替代更早的「{label}」快照；冲突时以本段为准）：\n{chunk}"
            )
        })
        .collect()
}

/// 追加行锚点是否仍在活跃历史里（水位线之后、不是只给人看的 notice、不是空占位）。
fn anchor_is_active(conn: &Connection, session_id: &str, anchor: &str) -> Result<bool> {
    let messages = db::list_messages(conn, session_id)?;
    let summary = db::get_session_summary(conn, session_id)?;
    let start = summary
        .as_ref()
        .and_then(|s| {
            messages
                .iter()
                .position(|m| m.id == s.upto_message_id)
                .map(|i| i + 1)
        })
        .unwrap_or(0);
    let Some(i) = messages.iter().position(|m| m.id == anchor) else {
        return Ok(false);
    };
    if i < start {
        return Ok(false);
    }
    let m = &messages[i];
    Ok(m.role != crate::turn::NOTICE_ROLE
        && !(m.role == "assistant" && m.content.trim().is_empty() && m.turn_meta.is_some()))
}

/// 准备一个稳定分段的头部基线；内容变化时把更新写成隐藏追加消息。
///
/// - 第一次见到这个 kind：把当前内容冻结成 `base = seen`，原样放回 system 头；
/// - 之后 `current == seen`：头部不变、不追加，前缀缓存可以原样复用；
/// - 变化且锚点有效：头部仍用 `base`，追加一条（或按长度分块多条）隐藏 user
///   更新，并把 `seen` 推进到当前内容；
/// - 变化但没有有效锚点：只能重建这个 kind 的基线（清掉它自己的旧追加行）。
pub(crate) fn prepare_section(
    conn: &Connection,
    session_id: &str,
    kind: &str,
    current: &str,
    anchor: Option<&str>,
) -> Result<String> {
    let stored = db::get_section_snapshot(conn, session_id, kind)?;
    let Some((base, seen)) = stored else {
        db::upsert_section_snapshot(conn, session_id, kind, current, current, db::now_ms())?;
        return Ok(current.to_string());
    };
    if current == seen {
        return Ok(base);
    }
    let valid_anchor = match anchor {
        Some(a) if !a.is_empty() && anchor_is_active(conn, session_id, a)? => Some(a),
        _ => None,
    };
    if let Some(anchor) = valid_anchor {
        let rendered = render_section_update_messages(kind, current);
        let mut seq = db::max_context_append_seq(conn, session_id)?;
        let now = db::now_ms();
        for content in rendered {
            seq += 1;
            let row = ContextAppend {
                id: db::new_id(),
                session_id: session_id.to_string(),
                anchor_message_id: anchor.to_string(),
                seq,
                kind: kind.to_string(),
                content,
                created_at: now,
            };
            db::insert_context_append(conn, &row)?;
        }
        db::upsert_section_snapshot(conn, session_id, kind, &base, current, now)?;
        Ok(base)
    } else {
        db::delete_context_appends_kind(conn, session_id, kind)?;
        db::upsert_section_snapshot(
            conn,
            session_id,
            kind,
            current,
            current,
            db::now_ms(),
        )?;
        Ok(current.to_string())
    }
}

/// 历史硬裁剪之后重新冻结一个稳定分段：清掉它依赖旧锚点的追加行，`base = seen =
/// current`。调用方要同时把 system 头里的对应段换成当前内容。
pub(crate) fn rebase_section(
    conn: &Connection,
    session_id: &str,
    kind: &str,
    current: &str,
) -> Result<()> {
    db::delete_context_appends_kind(conn, session_id, kind)?;
    db::upsert_section_snapshot(
        conn,
        session_id,
        kind,
        current,
        current,
        db::now_ms(),
    )?;
    Ok(())
}

/// 读冻结进头部的分段基线（没有快照或基线为空时返回 `None`）。给回退重拼
/// system prompt 用：那一轮不能拿最新磁盘内容顶替已经冻结的头部。
pub(crate) fn frozen_section(
    conn: &Connection,
    session_id: &str,
    kind: &str,
) -> Result<Option<String>> {
    let Some((base, _seen)) = db::get_section_snapshot(conn, session_id, kind)? else {
        return Ok(None);
    };
    Ok((!base.is_empty()).then_some(base))
}

/// 找当前消息之前最近一条对模型可见的历史消息，作为追加行的锚点。
///
/// 跳过 `notice`（只给人看、不进模型回放），也跳过摘要水位线及之前的消息：
/// 那些消息下一轮会被摘要替代，锚上去的追加行会跟着被丢掉。
pub(crate) fn previous_model_anchor(
    conn: &Connection,
    session_id: &str,
    before_message_id: Option<&str>,
) -> Result<Option<String>> {
    let messages = db::list_messages(conn, session_id)?;
    let summary = db::get_session_summary(conn, session_id)?;
    let start = summary
        .as_ref()
        .and_then(|s| {
            messages
                .iter()
                .position(|m| m.id == s.upto_message_id)
                .map(|i| i + 1)
        })
        .unwrap_or(0);
    let end = match before_message_id {
        Some(id) => messages
            .iter()
            .position(|m| m.id == id)
            .unwrap_or(messages.len()),
        None => messages.len(),
    };
    if end <= start {
        return Ok(None);
    }
    for m in messages[start..end].iter().rev() {
        if m.role != crate::turn::NOTICE_ROLE {
            return Ok(Some(m.id.clone()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EndpointKind, Protocol, SessionSummary, Tier};
    use crate::state::AppState;
    use rusqlite::Connection;

    fn entry(id: &str, tier: &str, corrected: bool, content: &str) -> MemoryEntry {
        let line = if corrected {
            format!("- 【用户更正过】 {content}")
        } else {
            format!("- {content}")
        };
        MemoryEntry {
            id: id.into(),
            tier: tier.into(),
            corrected,
            line,
        }
    }

    fn temp_state(tag: &str) -> (AppState, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "kivai-snapshot-{tag}-{}.db",
            db::new_id()
        ));
        let state = AppState::new(path.clone()).expect("建临时 state");
        (state, path)
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn diff_reports_add_update_remove_and_ignores_quota_eviction() {
        let seen = vec![
            entry("a", "deep", false, "旧说法"),
            entry("b", "daily", false, "日常"),
            entry("c", "deep", false, "删掉"),
            entry("d", "deep", false, "被配额挤出"),
        ];
        let snapshot = MemorySnapshot {
            base: seen.clone(),
            seen,
        };
        let a_new = entry("a", "deep", true, "新说法");
        let b_old = entry("b", "daily", false, "日常");
        let d_old = entry("d", "deep", false, "被配额挤出");
        let e_new = entry("e", "daily", false, "新日常");
        let mut all = HashMap::new();
        for item in [&a_new, &b_old, &d_old, &e_new] {
            all.insert(item.id.clone(), item.clone());
        }
        let current = CurrentMemory {
            // d 仍然活跃，只是这轮超出注入配额，不在 visible 里。
            visible: vec![a_new.clone(), b_old.clone(), e_new.clone()],
            all,
        };

        let diff = diff_memory(&snapshot, &current);
        let text = render_update_messages(&diff.actions).join("\n");
        assert!(text.contains("更正（长期事实）"), "{text}");
        assert!(text.contains("旧「旧说法」→ 现在「新说法」"), "{text}");
        assert!(text.contains("用户亲口更正过"), "{text}");
        assert!(text.contains("不再保留（长期事实）"), "{text}");
        assert!(text.contains("删掉"), "{text}");
        assert!(text.contains("新增（最近了解）"), "{text}");
        assert!(text.contains("新日常"), "{text}");
        assert!(!text.contains("被配额挤出"), "配额挤出不算失效：{text}");
        assert_eq!(
            diff.next_seen
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "d", "e"]
        );

        // 同一个 seen 再 diff 一次不应重复通知。
        let second = diff_memory(
            &MemorySnapshot {
                base: snapshot.base.clone(),
                seen: diff.next_seen,
            },
            &current,
        );
        assert!(second.actions.is_empty());
    }

    #[test]
    fn diff_marks_tier_migration_as_update_with_both_tiers() {
        let old = entry("m", "daily", false, "经历");
        let snapshot = MemorySnapshot {
            base: vec![old.clone()],
            seen: vec![old],
        };
        let new = entry("m", "deep", false, "经历");
        let mut all = HashMap::new();
        all.insert(new.id.clone(), new.clone());
        let current = CurrentMemory {
            visible: vec![new],
            all,
        };
        let diff = diff_memory(&snapshot, &current);
        let text = render_update_messages(&diff.actions).join("\n");
        assert!(text.contains("最近了解 → 长期事实"), "{text}");
    }

    #[test]
    fn long_update_chunks_repeat_the_header_and_stay_under_budget() {
        let actions: Vec<MemoryAction> = (0..12)
            .map(|i| {
                MemoryAction::Add(entry(
                    &format!("id-{i}"),
                    "daily",
                    false,
                    &format!("内容{i}：{}", "字".repeat(250)),
                ))
            })
            .collect();
        let rendered = render_update_messages(&actions);
        assert!(rendered.len() > 1, "长变化要拆成多条追加消息");
        for chunk in &rendered {
            assert!(chunk.starts_with(UPDATE_HEADER));
            assert!(
                chunk.chars().count() <= MAX_UPDATE_MESSAGE_CHARS + 400,
                "单条追加消息过长：{}",
                chunk.chars().count()
            );
        }
    }

    #[test]
    fn head_snapshot_keeps_frozen_wording_and_update_rule() {
        assert_eq!(render_head_snapshot(&[]), "");
        let base = vec![
            entry("f", "deep", true, "住在上海"),
            entry("d", "daily", false, "最近在写 Rust"),
        ];
        let out = render_head_snapshot(&base);
        assert!(out.contains("关于这位用户，你早就知道这些"), "{out}");
        assert!(out.contains("【用户更正过】 住在上海"), "{out}");
        assert!(out.contains("最近还了解到"), "{out}");
        assert!(out.contains("最近在写 Rust"), "{out}");
        assert!(out.contains("用户亲口纠正过"), "{out}");
        assert!(out.contains("上下文更新"), "{out}");
        assert!(out.contains("更晚的更新为准"), "{out}");
    }

    #[test]
    fn replay_note_content_is_recognized_as_append() {
        let content = replay_note_content();
        assert!(content.starts_with(REPLAY_HEADER), "{content}");
        assert!(content.contains(tool_replay::NOTE.trim()));
        assert!(is_append_content(&content));
        let update = format!("{UPDATE_HEADER}\n- 新增");
        assert!(is_append_content(&update));
        assert!(!is_append_content("普通用户消息"));
    }

    #[test]
    fn previous_model_anchor_skips_notice_and_archive_watermark() {
        let (state, path) = temp_state("anchor");
        let (sid, m1, m2, m3, m4) = state
            .with_db(|conn| {
                db::upsert_endpoint(
                    conn,
                    "ep",
                    EndpointKind::Local,
                    "test",
                    "http://127.0.0.1:1",
                    Protocol::OpenAi,
                    None,
                )?;
                let s = db::create_session(conn, None, Some("ep"), Some("m"))?;
                let m1 = db::append_message(conn, &s.id, "user", "一问", None, None, None)?;
                let m2 = db::append_message(conn, &s.id, "assistant", "一答", None, None, None)?;
                let m3 = db::append_message(
                    conn,
                    &s.id,
                    crate::turn::NOTICE_ROLE,
                    "失败通知",
                    None,
                    None,
                    None,
                )?;
                let m4 = db::append_message(conn, &s.id, "assistant", "二答", None, None, None)?;
                Ok((s.id, m1, m2, m3, m4))
            })
            .unwrap();
        let _ = m1;
        let _ = m3;

        state
            .with_db(|conn| {
                // 没有摘要水位线：最后一条可见消息是 m4（notice 会被跳过）。
                assert_eq!(
                    previous_model_anchor(conn, &sid, None)?,
                    Some(m4.id.clone())
                );
                // 新用户消息之前：跳过它前面的 notice，锚到 m2。
                assert_eq!(
                    previous_model_anchor(conn, &sid, Some(&m4.id))?,
                    Some(m2.id.clone())
                );

                // 水位线在 m2：之后只剩 m3 notice，没有可锚定的可见消息。
                db::upsert_session_summary(
                    conn,
                    &SessionSummary {
                        session_id: sid.clone(),
                        summary: "摘要".into(),
                        upto_message_id: m2.id.clone(),
                        upto_created_at: m2.created_at,
                        covered_count: 2,
                        deep_on: false,
                        created_at: 0,
                        imported_at: None,
                        upto_tool_round_seq: None,
                    },
                )?;
                assert_eq!(previous_model_anchor(conn, &sid, Some(&m4.id))?, None);
                // 不带 before 时只看水位线之后的可见消息：m4 仍然可锚。
                assert_eq!(
                    previous_model_anchor(conn, &sid, None)?,
                    Some(m4.id.clone())
                );
                Ok(())
            })
            .unwrap();

        drop(state);
        cleanup(&path);
    }

    #[test]
    fn prepare_freezes_base_appends_updates_and_rebases() {
        let (state, path) = temp_state("prepare");
        let (sid, daily_id) = state
            .with_db(|conn| {
                db::upsert_endpoint(
                    conn,
                    "ep",
                    EndpointKind::Local,
                    "test",
                    "http://127.0.0.1:1",
                    Protocol::OpenAi,
                    None,
                )?;
                crate::deep::settings::set_enabled(conn, true)?;
                let s = db::create_session(conn, None, Some("ep"), Some("m"))?;
                let d = db::insert_memory(
                    conn,
                    "用户喜欢猫",
                    Some(&s.id),
                    Tier::Daily,
                    false,
                )?;
                Ok((s.id, d.id))
            })
            .unwrap();

        state
            .with_db(|conn| {
                let first = prepare_for_turn(conn, &sid, true, None)?;
                assert!(first.head.contains("用户喜欢猫"), "{}", first.head);
                assert!(db::list_context_appends(conn, &sid)?.is_empty());

                db::update_memory(conn, &daily_id, "用户喜欢狗")?;
                db::insert_memory(
                    conn,
                    "用户住在上海",
                    Some(&sid),
                    Tier::Daily,
                    false,
                )?;

                // 有锚点：只追加更新，头部 base 逐字不变。
                let second = prepare_for_turn(conn, &sid, true, Some("anchor-1"))?;
                assert_eq!(second.head, first.head, "冻结的头部快照不该变");
                let rows = db::list_context_appends(conn, &sid)?;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].kind, "memory");
                assert_eq!(rows[0].anchor_message_id, "anchor-1");
                let text = &rows[0].content;
                assert!(text.starts_with(UPDATE_HEADER), "{text}");
                assert!(text.contains("更正") && text.contains("用户喜欢狗"), "{text}");
                assert!(text.contains("新增") && text.contains("用户住在上海"), "{text}");

                // 状态没再变：不重复追加。
                let third = prepare_for_turn(conn, &sid, true, Some("anchor-2"))?;
                assert_eq!(third.head, first.head);
                assert_eq!(db::list_context_appends(conn, &sid)?.len(), 1);

                // 没有锚点可挂：重建基线，追加行清空，头部换成当前记忆。
                db::update_memory(conn, &daily_id, "用户喜欢兔")?;
                let fourth = prepare_for_turn(conn, &sid, true, None)?;
                assert!(fourth.head.contains("用户喜欢兔"), "{}", fourth.head);
                assert!(!fourth.head.contains("用户喜欢猫"));
                assert!(db::list_context_appends(conn, &sid)?.is_empty());

                // rebase 也会重写头部并清掉追加行。
                let _ = prepare_for_turn(conn, &sid, true, Some("anchor-3"))?;
                db::update_memory(conn, &daily_id, "用户喜欢鱼")?;
                let _ = prepare_for_turn(conn, &sid, true, Some("anchor-4"))?;
                assert!(!db::list_context_appends(conn, &sid)?.is_empty());
                let rebased = rebase(conn, &sid)?;
                assert!(rebased.contains("用户喜欢鱼"), "{rebased}");
                assert!(db::list_context_appends(conn, &sid)?.is_empty());
                Ok(())
            })
            .unwrap();

        drop(state);
        cleanup(&path);
    }

    fn seed_snapshot(conn: &Connection, session_id: &str) {
        db::upsert_memory_snapshot(conn, session_id, "[]", "[]").unwrap();
        db::upsert_section_snapshot(conn, session_id, "project_memory", "基线", "基线", 0).unwrap();
        db::insert_context_append(
            conn,
            &ContextAppend {
                id: db::new_id(),
                session_id: session_id.to_string(),
                anchor_message_id: "anchor".into(),
                seq: 1,
                kind: "memory".into(),
                content: "测试追加".into(),
                created_at: 0,
            },
        )
        .unwrap();
    }

    fn has_snapshot_rows(conn: &Connection, session_id: &str) -> bool {
        db::get_memory_snapshot(conn, session_id).unwrap().is_some()
            || db::get_section_snapshot(conn, session_id, "project_memory")
                .unwrap()
                .is_some()
            || !db::list_context_appends(conn, session_id)
                .unwrap()
                .is_empty()
    }

    #[test]
    fn cleanup_hooks_remove_snapshots_and_appends() {
        let (state, path) = temp_state("cleanup");
        state
            .with_db(|conn| {
                // 1. clear_messages
                let s_clear = db::create_session(conn, None, None, None)?;
                seed_snapshot(conn, &s_clear.id);
                db::clear_messages(conn, &s_clear.id)?;
                assert!(!has_snapshot_rows(conn, &s_clear.id));

                // 2. delete_session：父会话 + 子 Agent 会话
                conn.execute(
                    "INSERT INTO projects (id, name, path, created_at, updated_at)
                     VALUES ('p0', '项目', 'C:/p0', 1, 1)",
                    [],
                )?;
                let parent = db::create_session(conn, Some("p0"), None, None)?;
                let child = db::create_subagent_session(
                    conn,
                    "p0",
                    &parent.id,
                    "子 Agent",
                    None,
                    None,
                )?;
                seed_snapshot(conn, &parent.id);
                seed_snapshot(conn, &child.id);
                db::delete_session(conn, &parent.id)?;
                assert!(!has_snapshot_rows(conn, &parent.id));
                assert!(!has_snapshot_rows(conn, &child.id));

                // 3. delete_project_data：项目下所有会话
                let s_proj = db::create_session(conn, Some("p0"), None, None)?;
                seed_snapshot(conn, &s_proj.id);
                db::delete_project_data(conn, "p0")?;
                assert!(!has_snapshot_rows(conn, &s_proj.id));
                Ok(())
            })
            .unwrap();
        drop(state);
        cleanup(&path);
    }

    #[test]
    fn section_snapshot_freezes_base_appends_changes_and_rebases() {
        let (state, path) = temp_state("section");
        state
            .with_db(|conn| {
                let s = db::create_session(conn, None, Some("ep"), Some("m"))?;
                let _u = db::append_message(conn, &s.id, "user", "问", None, None, None)?;
                let a = db::append_message(conn, &s.id, "assistant", "答", None, None, None)?;

                // 第一次冻结基线，不产生追加行。
                let base = prepare_section(conn, &s.id, "project_memory", "旧基线", Some(&a.id))?;
                assert_eq!(base, "旧基线");
                assert!(db::list_context_appends(conn, &s.id)?.is_empty());
                assert_eq!(
                    frozen_section(conn, &s.id, "project_memory")?.as_deref(),
                    Some("旧基线")
                );

                // 内容没变：头部不变、不追加。
                let base = prepare_section(conn, &s.id, "project_memory", "旧基线", Some(&a.id))?;
                assert_eq!(base, "旧基线");
                assert!(db::list_context_appends(conn, &s.id)?.is_empty());

                // 变化且锚点有效：返回旧基线，变化写成隐藏追加消息。
                let base = prepare_section(conn, &s.id, "project_memory", "新基线", Some(&a.id))?;
                assert_eq!(base, "旧基线");
                let rows = db::list_context_appends(conn, &s.id)?;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].kind, "project_memory");
                assert_eq!(rows[0].anchor_message_id, a.id);
                assert!(rows[0].content.starts_with(SECTION_UPDATE_HEADER));
                assert!(rows[0].content.contains("项目记忆"));
                assert!(rows[0].content.contains("新基线"));
                assert!(is_append_content(&rows[0].content));

                // 当前内容清空也要追加一条提醒。
                let _ = prepare_section(conn, &s.id, "project_memory", "", Some(&a.id))?;
                let rows = db::list_context_appends(conn, &s.id)?;
                assert_eq!(rows.len(), 2);
                assert!(rows[1].content.contains("这部分已清空"), "{}", rows[1].content);

                // 没有有效锚点：重建这个 kind 的基线并清掉它自己的追加行。
                let base = prepare_section(
                    conn,
                    &s.id,
                    "project_memory",
                    "锚点失效后的内容",
                    Some("missing"),
                )?;
                assert_eq!(base, "锚点失效后的内容");
                assert!(db::list_context_appends(conn, &s.id)?.is_empty());
                assert_eq!(
                    frozen_section(conn, &s.id, "project_memory")?.as_deref(),
                    Some("锚点失效后的内容")
                );

                // 其它 kind 相互独立。
                let _ = prepare_section(conn, &s.id, "git_context", "## Git 状态\nA", Some(&a.id))?;
                let base = prepare_section(conn, &s.id, "git_context", "## Git 状态\nB", Some(&a.id))?;
                assert_eq!(base, "## Git 状态\nA");
                let rows = db::list_context_appends(conn, &s.id)?;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].kind, "git_context");
                assert!(rows[0].content.contains("Git 快照"));
                assert!(rows[0].content.contains("## Git 状态\nB"));

                // rebase_section 重新冻结并清掉追加行。
                rebase_section(conn, &s.id, "git_context", "## Git 状态\nC")?;
                assert!(db::list_context_appends(conn, &s.id)?.is_empty());
                assert_eq!(
                    frozen_section(conn, &s.id, "git_context")?.as_deref(),
                    Some("## Git 状态\nC")
                );

                // reset_context_snapshot 一并清掉分段快照。
                db::reset_context_snapshot(conn, &s.id)?;
                assert!(frozen_section(conn, &s.id, "project_memory")?.is_none());
                assert!(frozen_section(conn, &s.id, "git_context")?.is_none());
                Ok(())
            })
            .unwrap();

        drop(state);
        cleanup(&path);
    }

    #[test]
    fn section_update_chunks_long_content_and_marks_parts() {
        let (state, path) = temp_state("section-chunk");
        let long = "甲".repeat(5000);
        state
            .with_db(|conn| {
                let s = db::create_session(conn, None, Some("ep"), Some("m"))?;
                let _u = db::append_message(conn, &s.id, "user", "问", None, None, None)?;
                let a = db::append_message(conn, &s.id, "assistant", "答", None, None, None)?;
                let _ = prepare_section(conn, &s.id, "legacy_tools", "旧元数据", Some(&a.id))?;
                let base = prepare_section(conn, &s.id, "legacy_tools", &long, Some(&a.id))?;
                assert_eq!(base, "旧元数据");
                let rows = db::list_context_appends(conn, &s.id)?;
                assert!(rows.len() >= 2, "超长内容要分块，实际 {} 条", rows.len());
                let total = rows.len();
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row.kind, "legacy_tools");
                    assert!(row.content.starts_with(SECTION_UPDATE_HEADER));
                    assert!(is_append_content(&row.content));
                    assert!(row.content.chars().count() <= MAX_UPDATE_MESSAGE_CHARS);
                    assert!(
                        row.content.contains(&format!("（{}/{}）", i + 1, total)),
                        "第 {} 块缺少分段标记: {}",
                        i + 1,
                        row.content
                    );
                    assert!(row.content.contains("更早的工具调用元数据"));
                }
                Ok(())
            })
            .unwrap();

        drop(state);
        cleanup(&path);
    }
}
