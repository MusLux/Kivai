//! 工具目录与按需加载状态。
//!
//! 这一层只回答两个问题：**有哪些组**、**这一轮哪些组已经加载**。
//! 它不判断工具能不能用——权限、工作目录、扩展可见性仍然是 `ToolSet` 和
//! `agent::run_tool` 的事。加载只改“请求里带不带 schema”，不改任何授权。
//!
//! ## 为什么状态要是 sticky
//!
//! Ollama 的前缀缓存只复用**字节完全相同**的前缀。工具定义在系统块前面，每轮
//! 把加载过的组抽掉再装回去，会让整段系统提示词和历史重新 prefill。所以
//! “加载”不是一次请求的事，而是**会话内只增不减**的事；清理只发生在上下文
//! 压缩、新建会话或用户改档位时。

use crate::domain::ToolSpec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// 自动档的触发线：工具声明估算占上下文窗口的比例。
pub const AUTO_CONTEXT_PERCENT: usize = 10;
/// 自动档的触发线：eligible 工具数量。超过这个数，即使窗口很大也按需加载。
pub const AUTO_TOOL_COUNT: usize = 20;
/// 一个会话最多同时加载多少个组。到顶就拒绝新的加载，不在对话中途淘汰——
/// 淘汰会改工具数组，得不偿失。
pub const MAX_ACTIVE_GROUPS: usize = 20;

/// 工具加载档位。`Off` 不是“关掉工具”，是“关掉按需加载”。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolLoading {
    /// 全部 eligible 工具常驻，不出现索引和 `kivai_load`。
    Off,
    /// 工具声明超过阈值才按需加载。
    #[default]
    Auto,
    /// 始终只常驻 core，其余按需。
    On,
}

impl ToolLoading {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolLoading::Off => "off",
            ToolLoading::Auto => "auto",
            ToolLoading::On => "on",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => ToolLoading::Off,
            "on" => ToolLoading::On,
            _ => ToolLoading::Auto,
        }
    }
}

/// 一个可按需加载的组。`id` 是稳定身份，`label` 是给人看的名字。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolGroup {
    pub id: String,
    pub label: String,
    pub tools: Vec<String>,
}

impl ToolGroup {
    /// 索引里的一行：`- ui：窗口与控件（5 个工具）`。
    pub fn index_line(&self) -> String {
        format!("- {}：{}（{} 个工具）", self.id, self.label, self.tools.len())
    }
}

/// `kivai_load` 能看到的目录。由 `ToolSet` 实现；`ToolCtx` 只拿 trait object。
pub trait ToolCatalog: Send + Sync {
    fn groups(&self) -> Vec<ToolGroup>;
    fn active_groups(&self) -> Vec<String>;
    fn activate(&self, groups: &[String]) -> Result<Vec<String>, String>;
    /// 工具清单/提示词相关状态的版本号。变了就说明系统头需要重拼。
    fn revision(&self) -> u64 {
        0
    }
}

/// 一个会话的加载状态。放在 `AppState` 里按会话 id 存，`ToolSet` 只克隆一份
/// `Arc`，所以 `kivai_load` 改了之后，下一轮循环立刻能读到。
pub struct ActivationState {
    groups: Mutex<BTreeSet<String>>,
    deferred: AtomicBool,
    mode: Mutex<Option<ToolLoading>>,
    revision: AtomicU64,
}

impl Default for ActivationState {
    fn default() -> Self {
        Self {
            groups: Mutex::new(BTreeSet::new()),
            deferred: AtomicBool::new(false),
            mode: Mutex::new(None),
            revision: AtomicU64::new(0),
        }
    }
}

impl ActivationState {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// 按档位准备这一轮的加载状态。
    ///
    /// - 档位变了：清空已加载组，重新判断；
    /// - `Off`：清空，全部常驻；
    /// - `On`：按需；
    /// - `Auto`：从“关”可以升到“开”，但一旦开了就不在会话中途降回去——
    ///   降回去会改工具数组，把缓存打掉。工具变少时继续按需没有坏处。
    pub fn prepare(&self, mode: ToolLoading, auto_should_defer: bool) {
        let changed = {
            let mut current = lock(&self.mode);
            let changed = *current != Some(mode);
            *current = Some(mode);
            changed
        };
        if changed {
            self.clear_groups();
        }

        let next = match mode {
            ToolLoading::Off => false,
            ToolLoading::On => true,
            ToolLoading::Auto => {
                self.deferred.load(Ordering::Relaxed) || auto_should_defer
            }
        };
        let was_deferred = self.deferred.swap(next, Ordering::Relaxed);
        if was_deferred != next {
            self.bump_revision();
        }
        if !next {
            self.clear_groups();
        }
    }

    pub fn deferred(&self) -> bool {
        self.deferred.load(Ordering::Relaxed)
    }

    /// 状态版本号：只有真正改了工具清单/提示词布局时才递增。
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn active(&self) -> BTreeSet<String> {
        lock(&self.groups).clone()
    }

    pub fn contains(&self, group: &str) -> bool {
        lock(&self.groups).contains(group)
    }

    pub fn clear_groups(&self) {
        let mut groups = lock(&self.groups);
        if !groups.is_empty() {
            groups.clear();
            self.bump_revision();
        }
    }

    /// 权限档/工作目录/扩展开关变化后，把不再 eligible 的组剔掉。
    pub fn retain(&self, allowed: &BTreeSet<String>) {
        let mut groups = lock(&self.groups);
        let before = groups.len();
        groups.retain(|g| allowed.contains(g));
        if groups.len() != before {
            self.bump_revision();
        }
    }

    /// 原子地加载一批组。任何一组不合法就一个都不加。
    pub fn activate(
        &self,
        ids: &[String],
        allowed: &BTreeSet<String>,
        max_groups: usize,
    ) -> Result<Vec<String>, String> {
        let mut wanted = BTreeSet::new();
        for raw in ids {
            let id = raw.trim();
            if id.is_empty() {
                continue;
            }
            if !allowed.contains(id) {
                let mut available: Vec<&str> = allowed.iter().map(String::as_str).collect();
                available.sort_unstable();
                return Err(format!(
                    "没有可加载的工具组「{id}」。现在能加载的是：{}。",
                    if available.is_empty() {
                        "（没有）".to_string()
                    } else {
                        available.join("、")
                    }
                ));
            }
            wanted.insert(id.to_string());
        }
        if wanted.is_empty() {
            return Err("没有指定要加载的工具组。".to_string());
        }

        let mut groups = lock(&self.groups);
        let mut next: BTreeSet<String> = groups.clone();
        next.extend(wanted.iter().cloned());
        if next.len() > max_groups {
            return Err(format!(
                "这个会话已经加载了 {} 个工具组，最多 {} 个。先用完手头的，或者等上下文压缩后再加载。",
                groups.len(),
                max_groups
            ));
        }
        let added = next.len() != groups.len();
        *groups = next;
        if added {
            self.bump_revision();
        }
        Ok(wanted.into_iter().collect())
    }
}

/// 这一轮**生效**的加载档位。
///
/// 深度AI 关着时恒为 [`ToolLoading::Off`]：关掉深度AI 不等于没有本机工具
/// （工作目录可用就照常发），但按需加载属于深度AI 这一层，关着时一律全量常驻，
/// 免得出现「关掉深度AI 之后终端反而要先用 `kivai_load` 装一次」这种只在半边
/// 生效的行为。库里存的档位保留，重新打开深度AI 后照旧生效。
pub fn effective(deep_on: bool, mode: ToolLoading) -> ToolLoading {
    if deep_on {
        mode
    } else {
        ToolLoading::Off
    }
}

/// 自动档判断。`spec_chars` 是所有 eligible 工具声明序列化后的字符数。
///
/// 用 `字符数 / 4` 估 token，不引入 tokenizer 依赖：这个数只用来决定“要不要
/// 开始按需加载”，不参与计费或硬预算。
pub fn auto_should_defer(
    spec_chars: usize,
    context_window: usize,
    tool_count: usize,
) -> bool {
    let window = context_window.max(1);
    let estimated_tokens = spec_chars / 4;
    estimated_tokens * 100 >= window * AUTO_CONTEXT_PERCENT
        || tool_count >= AUTO_TOOL_COUNT
}

/// 估算一组声明的字符数。工具名、说明和参数 schema 都算。
pub fn specs_chars(specs: &[ToolSpec]) -> usize {
    specs
        .iter()
        .map(|spec| {
            spec.name.len()
                + spec.description.len()
                + serde_json::to_string(&spec.parameters)
                    .map(|v| v.len())
                    .unwrap_or(0)
        })
        .sum()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn auto_uses_either_threshold() {
        // 64k 窗口的 10% 是 6400 token；字符数 / 4 估算，所以 26k 字符才越线。
        assert!(!auto_should_defer(4_000, 64_000, 9));
        assert!(auto_should_defer(26_000, 64_000, 9)); // 10%
        assert!(auto_should_defer(1_000, 128_000, 20)); // 20 个工具
    }

    #[test]
    fn deep_off_forces_full_loading() {
        assert_eq!(effective(false, ToolLoading::Auto), ToolLoading::Off);
        assert_eq!(effective(false, ToolLoading::On), ToolLoading::Off);
        assert_eq!(effective(true, ToolLoading::Auto), ToolLoading::Auto);
        assert_eq!(effective(true, ToolLoading::On), ToolLoading::On);
    }

    #[test]
    fn activation_is_atomic_and_idempotent() {
        let state = ActivationState::new();
        let allowed = allowed(&["ui", "shell"]);
        let first = state.activate(&["ui".into()], &allowed, 3).unwrap();
        assert_eq!(first, vec!["ui"]);
        let again = state.activate(&["ui".into()], &allowed, 3).unwrap();
        assert_eq!(again, vec!["ui"]);
        assert!(state.activate(&["ui".into(), "nope".into()], &allowed, 3).is_err());
        assert!(state.contains("ui"));
        assert!(!state.contains("nope"));
    }

    #[test]
    fn activation_refuses_over_the_cap() {
        let state = ActivationState::new();
        let allowed = allowed(&["a", "b", "c"]);
        assert!(state.activate(&["a".into(), "b".into()], &allowed, 1).is_err());
        assert!(state.active().is_empty());
    }

    #[test]
    fn off_clears_and_on_keeps() {
        let state = ActivationState::new();
        let allowed = allowed(&["ui"]);
        state.prepare(ToolLoading::On, false);
        state.activate(&["ui".into()], &allowed, 3).unwrap();
        state.prepare(ToolLoading::Off, false);
        assert!(!state.deferred());
        assert!(state.active().is_empty());

        state.prepare(ToolLoading::Auto, true);
        assert!(state.deferred());
        state.activate(&["ui".into()], &allowed, 3).unwrap();
        // 自动档不会在会话中途降回全量。
        state.prepare(ToolLoading::Auto, false);
        assert!(state.deferred());
        assert!(state.contains("ui"));
    }

    #[test]
    fn changing_mode_clears_groups() {
        let state = ActivationState::new();
        let allowed = allowed(&["ui"]);
        state.prepare(ToolLoading::On, false);
        state.activate(&["ui".into()], &allowed, 3).unwrap();
        state.prepare(ToolLoading::Off, false);
        state.prepare(ToolLoading::On, false);
        assert!(state.active().is_empty());
    }

    #[test]
    fn revision_tracks_real_catalog_changes_only() {
        let state = ActivationState::new();
        let all = allowed(&["ui", "shell"]);
        let start = state.revision();

        // 重复准备同一档位、空组清理、无效加载都不改工具清单。
        state.prepare(ToolLoading::On, false);
        let deferred_on = state.revision();
        state.prepare(ToolLoading::On, false);
        state.clear_groups();
        let _ = state.activate(&["nope".into()], &all, 3);
        assert_eq!(state.revision(), deferred_on);
        assert!(deferred_on > start);

        // 真正加载新组才递增；再加载同一组不递增。
        state.activate(&["ui".into()], &all, 3).unwrap();
        let loaded = state.revision();
        assert!(loaded > deferred_on);
        state.activate(&["ui".into()], &all, 3).unwrap();
        assert_eq!(state.revision(), loaded);

        // 权限收窄抹掉一个组要递增；清理空集不递增。
        state.activate(&["shell".into()], &all, 3).unwrap();
        let two = state.revision();
        assert!(two > loaded);
        state.retain(&allowed(&["ui"]));
        assert!(state.revision() > two);
        let one = state.revision();
        state.retain(&allowed(&["ui"]));
        assert_eq!(state.revision(), one);
        state.clear_groups();
        assert!(state.revision() > one);
        let empty = state.revision();
        state.clear_groups();
        assert_eq!(state.revision(), empty);
    }

    #[test]
    fn revision_bumps_when_deferred_flag_flips() {
        let state = ActivationState::new();
        state.prepare(ToolLoading::Off, false);
        let off = state.revision();
        state.prepare(ToolLoading::Auto, true);
        assert!(state.revision() > off);
    }
}
