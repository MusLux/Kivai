//! 按模型目录声明的上下文窗口算预算。
//!
//! Kivai 是通用 Agent，不能按某台机器的显存或 Local/Cloud 标签猜窗口。窗口只有
//! 两个来源：
//!
//! 1. 服务商模型目录里该模型的 `contextWindow`（模型实际支持的上下文长度）；
//! 2. 没填时（`0`）的通用兜底值 [`DEFAULT_CONTEXT_WINDOW`]。
//!
//! 预算分两层：
//!
//! - **压缩阈值**：`窗口 − 输出预留（封顶 20k） − min(13k, 有效窗口/4)`。
//!   这是「上下文用到多少该压缩」的唯一一条线；判断时用服务商上一次实际返回的
//!   token 数加新增内容的估算，不再拿历史配额当触发线；
//! - **分配预算**：**全局** `min(窗口 × 80%, 窗口 − 输出预留 − 安全余量)`；
//!   **工具子预算** `min(窗口 × 30%, 全局)`；**历史子预算** `全局 − 工具子预算`。
//!   这两份只决定历史裁剪的目标和本轮工具结果的预留，不各自触发压缩。
//!
//! 输出预留封顶 20k：大窗口模型的输出上限可能写得很夸张
//! （例如 1M 模型填 393k），全额扣会把输入挤到窗口一半以下；实际上尾部输出
//! 预留 20k 已经足够覆盖常见完整回答和估算误差。
//!
//! 不按模型探测、不按服务商报告学习：同一服务商下每个模型的窗口可能不同，
//! 读出来也不代表用户想按它算。窗口只由用户在模型目录里声明。
//!
//! 注意 [`history_budget_tokens`] 统计的是**整个回放数组**——`turn::trim_history`
//! 会把 system prompt（含记忆和会话摘要）一起算进去。所以它是「system + 记忆 +
//! 历史」的上限，比字面上的「历史占多少」更保守。

/// 模型目录里没填窗口时的通用兜底值。
///
/// 64k 对 32k–64k 的小模型安全；主流云端模型窗口更大，用户可以在模型目录里
/// 改成 128k/200k，Kivai 会按填的值算预算，并给 Ollama 发 `num_ctx`。
pub const DEFAULT_CONTEXT_WINDOW: usize = 64_000;

/// 用户在设置里能填的最大窗口。更大的值多半是误输入。
pub const MAX_CONTEXT_LENGTH: u32 = 2_000_000;

/// 输入最多占窗口的百分比；剩下的留给输出和估算误差。
const CONTEXT_SHARE_PERCENT: usize = 80;

/// 工具上下文最多占窗口的百分比。
const TOOL_SHARE_PERCENT: usize = 30;

/// 没声明 `max_tokens` 时，至少给输出留这么多。
const MIN_OUTPUT_RESERVE: usize = 8_000;

/// 输出预留的封顶值：不管模型声明了多大的 `max_tokens`，都不超过这么多。
pub const OUTPUT_RESERVE_CAP: usize = 20_000;

/// 自动压缩阈值在有效窗口之外再留的固定缓冲（给估算误差和少量增长）。
pub const AUTOCOMPACT_BUFFER_TOKENS: usize = 13_000;

/// 没有实测基线时，粗略估算值的保守放大（4/3，向上取整）的分母。
const ESTIMATE_PAD_DEN: usize = 3;

/// 安全余量至少留这么多，给 token 估算误差和协议包装。
const MIN_SAFETY_MARGIN: usize = 2_000;

/// `0` 表示没填、按默认值，其余按用户填的值。
pub fn effective_context_window(configured: u32) -> usize {
    if configured == 0 {
        DEFAULT_CONTEXT_WINDOW
    } else {
        configured as usize
    }
}

/// 给输出留的 token。
///
/// 用户声明了 `max_tokens` 就按它留；没声明时按 `max(8k, 窗口×10%)` 估。
/// 上限同时受 [`OUTPUT_RESERVE_CAP`]（20k）和窗口一半约束：再大就不是「留输出」，
/// 而是把输入挤没了。
pub fn output_reserve_tokens(window: usize, max_tokens: Option<u32>) -> usize {
    let configured = max_tokens.unwrap_or(0) as usize;
    let wanted = if configured > 0 {
        configured
    } else {
        (window / 10).max(MIN_OUTPUT_RESERVE)
    };
    wanted
        .min(OUTPUT_RESERVE_CAP)
        .min(window / 2)
}

/// 安全余量：`max(2k, 窗口×1%)`，但不超过窗口的 10%。
fn safety_margin_tokens(window: usize) -> usize {
    (window / 100).max(MIN_SAFETY_MARGIN).min(window / 10)
}

/// 给模型输出预留之后，真正能用来放输入的窗口。
pub fn effective_window_tokens(window: usize, max_tokens: Option<u32>) -> usize {
    window.saturating_sub(output_reserve_tokens(window, max_tokens))
}

/// 自动压缩阈值：上下文（实测基线 + 增量估算）超过这条线就整理较早的对话。
///
/// 固定缓冲 13k 在极小窗口下按有效窗口的 1/4 封顶，避免 8k 这类小模型被
/// 13k 直接算成负数、每轮都压缩。
pub fn compact_threshold_tokens(window: usize, max_tokens: Option<u32>) -> usize {
    let effective = effective_window_tokens(window, max_tokens);
    let buffer = AUTOCOMPACT_BUFFER_TOKENS.min(effective / 4);
    effective.saturating_sub(buffer)
}

/// 估算值进入压缩判断前的保守放大：向上取整 `tokens × 4/3`。
///
/// 只用于「拿不到实测基线」的退化路径；有实测值时直接用实测基线加增量。
pub fn pad_estimate_tokens(tokens: usize) -> usize {
    // ceil(4n/3) = n + ceil(n/3)，拆开算避免乘 4 时溢出。
    let extra = tokens
        .saturating_add(ESTIMATE_PAD_DEN - 1)
        / ESTIMATE_PAD_DEN;
    tokens.saturating_add(extra)
}

/// 一次请求里输入（历史 + 工具 + 固定开销）的总预算。
///
/// 取 80% 和「窗口 − 输出 − 安全余量」的较小值：哪个更紧就听哪个。
pub fn global_context_budget_tokens(window: usize, max_tokens: Option<u32>) -> usize {
    let by_window = window.saturating_mul(CONTEXT_SHARE_PERCENT) / 100;
    let by_output = window
        .saturating_sub(output_reserve_tokens(window, max_tokens))
        .saturating_sub(safety_margin_tokens(window));
    by_window.min(by_output)
}

/// 全局预算里给本轮工具结果留的份额。
///
/// 真实发出去的工具上下文由生成层的单条限长和本轮轮次决定；这个数只用来从
/// 历史预算里扣出一块预留，防止历史把窗口吃光。
pub fn tool_context_budget_tokens(window: usize, max_tokens: Option<u32>) -> usize {
    let global = global_context_budget_tokens(window, max_tokens);
    (window.saturating_mul(TOOL_SHARE_PERCENT) / 100).min(global)
}

/// 回放历史（含 system prompt）的分配预算：全局预算里扣掉工具那一份。
///
/// 只作为裁剪时的目标水位，不再充当压缩触发线。
pub fn history_budget_tokens(window: usize, max_tokens: Option<u32>) -> usize {
    global_context_budget_tokens(window, max_tokens)
        .saturating_sub(tool_context_budget_tokens(window, max_tokens))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_falls_back_to_64k() {
        let w = effective_context_window(0);
        assert_eq!(w, 64_000);
        assert_eq!(global_context_budget_tokens(w, None), 51_200);
        assert_eq!(history_budget_tokens(w, None), 32_000);
        assert_eq!(tool_context_budget_tokens(w, None), 19_200);
        // 输出预留 8k，有效窗口 56k，缓冲 13k。
        assert_eq!(compact_threshold_tokens(w, None), 43_000);
    }

    #[test]
    fn small_windows_scale_down() {
        let w = effective_context_window(8_192);
        assert_eq!(w, 8_192);
        assert_eq!(output_reserve_tokens(w, None), 4_096);
        assert_eq!(global_context_budget_tokens(w, None), 3_277);
        assert_eq!(history_budget_tokens(w, None), 820);
        assert_eq!(tool_context_budget_tokens(w, None), 2_457);
        // 有效窗口 4k，13k 缓冲按 1/4 封顶成 1k。
        assert_eq!(compact_threshold_tokens(w, None), 3_072);
    }

    #[test]
    fn large_windows_scale_with_the_window() {
        // 512k、没声明输出：输出预留封顶 20k，80% 仍是全局预算的瓶颈。
        assert_eq!(global_context_budget_tokens(512_000, None), 409_600);
        assert_eq!(tool_context_budget_tokens(512_000, None), 153_600);
        assert_eq!(history_budget_tokens(512_000, None), 256_000);
        assert_eq!(compact_threshold_tokens(512_000, None), 479_000);

        // 1M、输出声明 393k：声明值被封顶到 20k，80% 重新成为瓶颈，历史拿到一半窗口。
        assert_eq!(output_reserve_tokens(1_000_000, Some(393_216)), 20_000);
        assert_eq!(global_context_budget_tokens(1_000_000, Some(393_216)), 800_000);
        assert_eq!(tool_context_budget_tokens(1_000_000, Some(393_216)), 300_000);
        assert_eq!(history_budget_tokens(1_000_000, Some(393_216)), 500_000);
        assert_eq!(compact_threshold_tokens(1_000_000, Some(393_216)), 967_000);

        // 256k 没声明输出：预留封顶 20k，阈值 = 256k − 20k − 13k。
        assert_eq!(output_reserve_tokens(256_000, None), 20_000);
        assert_eq!(compact_threshold_tokens(256_000, None), 223_000);
    }

    #[test]
    fn zero_max_tokens_means_unset() {
        for w in [8_192usize, 64_000, 512_000] {
            assert_eq!(
                global_context_budget_tokens(w, Some(0)),
                global_context_budget_tokens(w, None)
            );
            assert_eq!(
                history_budget_tokens(w, Some(0)),
                history_budget_tokens(w, None)
            );
            assert_eq!(
                tool_context_budget_tokens(w, Some(0)),
                tool_context_budget_tokens(w, None)
            );
        }
    }

    #[test]
    fn output_reserve_never_takes_more_than_half_the_window() {
        assert_eq!(output_reserve_tokens(32_768, Some(100_000)), 16_384);
        // 声明值超过 20k 封顶，不再跟着模型写多大的输出上限走。
        assert_eq!(output_reserve_tokens(64_000, Some(393_216)), 20_000);
        // 声明值在合理范围内就按声明值留。
        assert_eq!(output_reserve_tokens(64_000, Some(8_192)), 8_192);
    }

    #[test]
    fn threshold_never_exceeds_window() {
        for w in [0usize, 1, 10, 100, 8_192, 32_768, 64_000, 128_000, 200_000, 512_000, 1_000_000] {
            for max in [None, Some(0), Some(8_192), Some(393_216)] {
                let threshold = compact_threshold_tokens(w, max);
                assert!(threshold <= w, "W={w} max={max:?} 阈值超过了窗口");
                let effective = effective_window_tokens(w, max);
                assert!(threshold <= effective, "阈值超过了有效窗口 {effective}");
                assert!(threshold + output_reserve_tokens(w, max) <= w);
            }
        }
    }

    #[test]
    fn estimate_padding_rounds_up() {
        assert_eq!(pad_estimate_tokens(0), 0);
        assert_eq!(pad_estimate_tokens(1), 2);
        assert_eq!(pad_estimate_tokens(3), 4);
        assert_eq!(pad_estimate_tokens(30_000), 40_000);
        assert_eq!(pad_estimate_tokens(usize::MAX), usize::MAX);
    }

    #[test]
    fn tiny_window_does_not_panic() {
        for w in [0usize, 1, 10, 100] {
            assert_eq!(
                history_budget_tokens(w, None) + tool_context_budget_tokens(w, None),
                global_context_budget_tokens(w, None)
            );
        }
        assert_eq!(history_budget_tokens(1, None), 0);
        assert_eq!(tool_context_budget_tokens(1, None), 0);
    }

    #[test]
    fn the_two_budgets_add_up_to_the_global_budget() {
        for w in [8_192usize, 32_768, 64_000, 128_000, 200_000, 512_000, 1_000_000] {
            let global = global_context_budget_tokens(w, None);
            assert_eq!(
                history_budget_tokens(w, None) + tool_context_budget_tokens(w, None),
                global,
                "W={w} 两份预算应该正好加起来等于全局预算"
            );
            assert!(
                global <= w * 80 / 100,
                "W={w} 全局预算超过了窗口的 80%"
            );
        }
    }
}
