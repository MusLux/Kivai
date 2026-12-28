//! 会话缓存漏命中统计。
//!
//! 这里只回答一个问题：**上一次请求已经发过的前缀，这次有多少被重新计费了？**
//! `miss = min(上一请求输入, 本请求输入) − 缓存读取`；单次不超过 1024 token
//! 算缓存断点粒度的噪声，不计数。
//!
//! 命中率不在这里算。消息脚注和会话统计的「最近一次命中率」直接用**单次回复**的
//! `缓存读取 ÷ 输入`；会话面板不再把漏命中反推成一个累计百分比。
//!
//! 会话面板另有一行自算的「可复用前缀命中率」：每次请求取
//! `base = min(上一请求输入, 本请求输入)`、`hit = min(缓存读取, base)`，
//! 显示 `Σhit ÷ Σbase`。它和漏命中共用同一条比较链、同一个重置点；新增内容
//! 不进分母，和单次命中率不是同一个口径，界面上必须单独注明。
//! 服务商从不报缓存时整段不参与（和漏命中一样看 `reported`）。
//!
//! ## 重置只认压缩
//!
//! 压缩后的请求是新上下文，不和压缩前的 prompt 比较：清空 `prev`。
//! 普通的 prompt 变短——工具回放降级、L2 裁剪、基础路摘掉工具对、模型切换——都
//! **不重置**，照常按 `min(prev, prompt) − cacheRead` 算漏命中（模型切换也不豁免）。
//!
//! 跨轮基准是上一轮**最后一次请求**的输入（`GenStats::context_tokens`）。
//! 压缩刚发生时 [`crate::turn::last_request_seed`] 不给种子；轮内压缩则由 agent
//! 循环在压缩成功后调用 [`CacheScan::reset`]。
//!
//! ## 有没有缓存能力看**字段**，不看值
//!
//! 一个会话的第一条消息缓存读取**必然是 0**（前面没有请求可命中）。拿「出现过
//! 读或写 > 0」当门槛，新会话就永远进不了统计，量到的 0% 也只能显示成「—」。
//!
//! 判据改成「服务商这次报没报缓存用量」：`cache_read_tokens` /
//! `cache_write_tokens` **字段存在**（哪怕值是 0）就算报过，第一条当种子，
//! 第二条起正常建立比较链。字段整个缺失才是「没报」，不参与。
//!
//! 本段一旦报过就保持粘性：此前报过、这次字段缺失（有的代理只在命中时才带明细）
//! 仍按读 0 算，避免整段漏命中被悄悄跳过。从没报过字段的整段不参与统计。
//!
//! 没有 prompt 用量的回复不更新基准（保留上一条），不会因为一条缺 usage 的
//! 回复把链路断掉。
//!
//! 判据只有 [`CacheScan::observe_stats`] 一处。agent 循环（[`crate::agent`]）
//! 和普通对话（[`crate::commands::run_plain`]）都往里喂**单次请求**的
//! [`GenStats`]：本函数把这次请求的增量写回同一个 `GenStats`，多轮再由
//! `agent::merge_stats` 相加。这样中途失败、被取消的轮次也自动只留下真正
//! 发生过的那些请求。

use crate::domain::GenStats;

/// 单次漏命中不超过这个数算前缀边界的噪声，不计数。
const CACHE_MISS_NOISE_TOKENS: u64 = 1024;

/// 上一轮最后一次请求的输入规模，用来算本轮第一个请求的漏命中。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PrevRequest {
    pub prompt_tokens: u64,
    /// 本会话此前是否**上报过缓存用量**（读或写字段存在，含 0）。
    ///
    /// 门槛是「字段存在」而不是「值 > 0」：第一条请求的缓存读取必然是 0，
    /// 不能让它把整段挡在统计外面。
    pub cache_reported: bool,
}

/// 按请求算漏命中。一轮（或一次普通对话请求）一个。
///
/// 它只持有「上一请求」和「本段有没有见过缓存上报」，累计值写回每个请求自己的
/// `GenStats`，由合并逻辑相加。
#[derive(Default)]
pub(crate) struct CacheScan {
    /// 上一次请求的输入。累计的是**相邻请求**，不是整段历史。
    prev_prompt: Option<u64>,
    /// 本段里出现过缓存上报（粘性，字段存在即算，含 0）。压缩后随新段重新起算。
    reported: bool,
    /// 下一份能和上一请求比较的统计，其前缀是被回放改写过的。
    ///
    /// 改写发生在请求拼装阶段（预览、整对丢、冷清理），这一请求和上一请求的
    /// 共享前缀必然分叉，漏命中是设计内的代价。标记只吃一次，而且只在真的
    /// 建立了比较、且漏命中超过噪声时落到统计上。
    expect_prefix_change: bool,
}

impl CacheScan {
    pub(crate) fn new(prev: Option<PrevRequest>) -> Self {
        Self {
            prev_prompt: prev.map(|p| p.prompt_tokens),
            reported: prev.is_some_and(|p| p.cache_reported),
            expect_prefix_change: false,
        }
    }

    /// 压缩后调用：下一请求重新当种子，不和压缩前的上下文比较。
    pub(crate) fn reset(&mut self) {
        self.prev_prompt = None;
        self.reported = false;
        self.expect_prefix_change = false;
    }

    /// 这一请求之前，回放正文被改写过：它测出来的漏命中属预期。
    ///
    /// 由 agent 循环在拿到 `TurnContext::replay_rewrote` 时调用一次。没有
    /// 比较基准（首个请求、刚压缩完）时不消耗标记，留给真正能比较的那次。
    pub(crate) fn expect_prefix_change(&mut self) {
        self.expect_prefix_change = true;
    }

    /// 看一次请求的 usage，把这次请求的增量写回它的 `GenStats`。
    ///
    /// `measured` 只看**字段在不在**，不看值大不大：一个会话第一条请求的缓存
    /// 读取必然为 0，拿「出现过 >0」当门槛会把整个新会话挡在统计外面。字段存在
    /// （含 0）就说明服务商这次报了缓存用量；字段整个缺失才是没报、不参与。
    ///
    /// 比较过但没超过噪声时写 `Some(0)` 而不是 `None`：前端据此区分
    /// 「量过，确实没有漏命中」和「这条请求没参与比较」（首个请求、压缩后）。
    pub(crate) fn observe_stats(&mut self, stats: &mut GenStats) {
        let Some(prompt) = stats.context_tokens else {
            // 没有 prompt 用量的回复不更新基准：保留上一条 `prev`，不断链。
            return;
        };
        if prompt == 0 {
            return;
        }
        let read = stats.cache_read_tokens.unwrap_or(0);
        let measured =
            stats.cache_read_tokens.is_some() || stats.cache_write_tokens.is_some();
        if let Some(prev) = self.prev_prompt
            && (self.reported || measured)
        {
            let base = prev.min(prompt);
            // 读取数偶尔会比前缀还大（缓存块按整块算），截到前缀，不记负漏命中。
            let hit = read.min(base);
            let miss = base - hit;
            let counted = miss > CACHE_MISS_NOISE_TOKENS;
            // 回放改写引起的漏命中：记下来，界面上标成「预期」。比较过就算
            // 用掉这个标记，不留给下一请求。
            let expected = std::mem::take(&mut self.expect_prefix_change);
            if counted && expected {
                stats.cache_miss_expected = true;
            }
            // 可复用前缀的分子分母按请求落库；噪声 floor 只影响漏命中计数，
            // 不影响这个比率。
            stats.cache_base_tokens = Some(base);
            stats.cache_hit_tokens = Some(hit);
            stats.cache_missed_tokens = Some(if counted { miss } else { 0 });
            stats.cache_miss_count = Some(if counted { 1 } else { 0 });
        }
        self.reported |= measured;
        self.prev_prompt = Some(prompt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(prompt: u64, read: u64, write: u64) -> GenStats {
        GenStats {
            context_tokens: Some(prompt),
            cache_read_tokens: (read > 0).then_some(read),
            cache_write_tokens: (write > 0).then_some(write),
            ..Default::default()
        }
    }

    fn seed(prompt: u64, reported: bool) -> Option<PrevRequest> {
        Some(PrevRequest {
            prompt_tokens: prompt,
            cache_reported: reported,
        })
    }

    /// 扫描段里的第一次请求只当种子：没有「上一请求」就无从比较。
    #[test]
    fn first_request_only_seeds() {
        let mut s = CacheScan::new(None);
        let mut stats = req(1_000, 0, 0);
        s.observe_stats(&mut stats);
        assert_eq!(stats.cache_missed_tokens, None);
        assert_eq!(stats.cache_miss_count, None);
        assert_eq!(stats.cache_base_tokens, None);
        assert_eq!(stats.cache_hit_tokens, None);
        assert!(s.prev_prompt.is_some());
    }

    /// 第一条必然读 0：字段存在就算报过，第二条起要建立比较链。
    ///
    /// 这是 2026-12-06 修掉的坑：以前要求「出现过读或写 > 0」才起算，
    /// 新会话第一条的 0 把整段永久挡在统计外面。
    #[test]
    fn zero_read_with_the_field_present_starts_the_chain() {
        let mut s = CacheScan::new(None);
        let mut first = GenStats {
            context_tokens: Some(2_000),
            cache_read_tokens: Some(0),
            ..Default::default()
        };
        s.observe_stats(&mut first);
        assert_eq!(first.cache_base_tokens, None, "第一条只当种子");

        let mut second = GenStats {
            context_tokens: Some(3_000),
            cache_read_tokens: Some(0),
            ..Default::default()
        };
        s.observe_stats(&mut second);
        assert_eq!(second.cache_base_tokens, Some(2_000));
        assert_eq!(second.cache_hit_tokens, Some(0));
        assert_eq!(second.cache_missed_tokens, Some(2_000));
        assert_eq!(second.cache_miss_count, Some(1));
    }

    /// 第一条请求本身就有非 0 读取（跨会话共享的固定前缀），原样保留。
    ///
    /// 它只当种子，不参与比较，但**读取数不能被统计改掉**——这是「新会话第一条
    /// 也能显示命中率」的依据，谁都不许在这里清零或吞掉。
    #[test]
    fn first_request_with_a_hit_keeps_its_read() {
        let mut s = CacheScan::new(None);
        let mut first = GenStats {
            context_tokens: Some(10_421),
            cache_read_tokens: Some(8_192),
            ..Default::default()
        };
        s.observe_stats(&mut first);
        assert_eq!(
            first.cache_read_tokens,
            Some(8_192),
            "第一条的读取不能被统计改掉"
        );
        assert_eq!(first.cache_base_tokens, None, "没有上一请求，不建比较链");
        assert_eq!(first.cache_missed_tokens, None);
        assert!(s.reported);
        assert_eq!(s.prev_prompt, Some(10_421));

        // 第二条开始正常建链，第一条的读取照旧留在它自己身上。
        let mut second = GenStats {
            context_tokens: Some(10_808),
            cache_read_tokens: Some(0),
            ..Default::default()
        };
        s.observe_stats(&mut second);
        assert_eq!(first.cache_read_tokens, Some(8_192));
        assert_eq!(second.cache_base_tokens, Some(10_421));
        assert_eq!(second.cache_missed_tokens, Some(10_421));
    }

    /// 正常命中：miss 低于噪声，写入 0（量过、没漏）。
    #[test]
    fn counts_small_miss_as_zero() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut stats = req(10_500, 9_500, 0);
        s.observe_stats(&mut stats);
        assert_eq!(stats.cache_missed_tokens, Some(0));
        assert_eq!(stats.cache_miss_count, Some(0));
    }

    /// 整段没读：超过噪声，记一次漏命中。
    #[test]
    fn counts_a_large_miss() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut stats = req(12_000, 5_000, 0);
        s.observe_stats(&mut stats);
        assert_eq!(stats.cache_base_tokens, Some(10_000));
        assert_eq!(stats.cache_hit_tokens, Some(5_000));
        assert_eq!(stats.cache_missed_tokens, Some(5_000));
        assert_eq!(stats.cache_miss_count, Some(1));
    }

    /// 噪声不计数，但它是「量过」的 0，不是缺数据。
    #[test]
    fn noise_floor_is_zero_not_missing() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut stats = req(10_000, 9_200, 0);
        s.observe_stats(&mut stats);
        assert_eq!(stats.cache_base_tokens, Some(10_000));
        assert_eq!(stats.cache_hit_tokens, Some(9_200));
        assert_eq!(stats.cache_missed_tokens, Some(0));
        assert_eq!(stats.cache_miss_count, Some(0));
    }

    /// 回放改写过的请求：漏命中照常计数，但标成「预期」，且只标一次。
    #[test]
    fn expected_prefix_change_labels_the_next_miss_once() {
        let mut s = CacheScan::new(seed(10_000, true));
        s.expect_prefix_change();
        let mut rewritten = req(12_000, 0, 0);
        s.observe_stats(&mut rewritten);
        assert_eq!(rewritten.cache_missed_tokens, Some(10_000));
        assert!(rewritten.cache_miss_expected, "改写引起的漏命中要能解释");

        let mut next = req(13_000, 0, 0);
        s.observe_stats(&mut next);
        assert_eq!(next.cache_missed_tokens, Some(12_000));
        assert!(!next.cache_miss_expected, "标记只吃一次");
    }

    /// 没有比较基准（首个请求）时不消耗标记：留给真正能比较的那次。
    #[test]
    fn expected_prefix_change_survives_a_request_without_a_base() {
        fn reported(prompt: u64) -> GenStats {
            GenStats {
                context_tokens: Some(prompt),
                cache_read_tokens: Some(0),
                ..Default::default()
            }
        }
        let mut s = CacheScan::new(None);
        s.expect_prefix_change();
        let mut first = reported(2_000);
        s.observe_stats(&mut first);
        assert!(!first.cache_miss_expected);
        assert!(s.expect_prefix_change, "没比较过，标记不能被吃掉");

        let mut second = reported(3_000);
        s.observe_stats(&mut second);
        assert!(second.cache_miss_expected);
    }

    /// prompt 变短不是重置：只有压缩才重置，普通裁剪/回放降级照常算漏命中。
    #[test]
    fn prompt_shrink_still_counts() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut shrunk = req(4_000, 1_000, 0);
        s.observe_stats(&mut shrunk);
        assert_eq!(shrunk.cache_base_tokens, Some(4_000));
        assert_eq!(shrunk.cache_hit_tokens, Some(1_000));
        assert_eq!(shrunk.cache_missed_tokens, Some(3_000));
        assert_eq!(shrunk.cache_miss_count, Some(1));
        assert_eq!(s.prev_prompt, Some(4_000));
    }

    /// 此前有过活动、这次读写都是 0：真的整段漏命中，不能当成「不报缓存」跳过。
    #[test]
    fn zero_cache_after_reporting_is_a_full_miss() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut stats = req(10_000, 0, 0);
        s.observe_stats(&mut stats);
        assert_eq!(stats.cache_base_tokens, Some(10_000));
        assert_eq!(stats.cache_hit_tokens, Some(0));
        assert_eq!(stats.cache_missed_tokens, Some(10_000));
        assert_eq!(stats.cache_miss_count, Some(1));
    }

    /// 服务商从不报缓存（或代理恒回 0）：整段保持沉默，不污染统计。
    #[test]
    fn no_cache_activity_ever_stays_silent() {
        let mut s = CacheScan::new(None);
        let mut first = req(1_000, 0, 0);
        s.observe_stats(&mut first);
        let mut second = req(2_000, 0, 0);
        s.observe_stats(&mut second);
        assert_eq!(first.cache_missed_tokens, None);
        assert_eq!(second.cache_missed_tokens, None);
        assert_eq!(first.cache_base_tokens, None);
        assert_eq!(second.cache_base_tokens, None);
    }

    /// 读取数比上一请求的输入还大：漏命中截到 0。
    #[test]
    fn clamps_read_to_base() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut stats = req(20_000, 15_000, 0);
        s.observe_stats(&mut stats);
        assert_eq!(stats.cache_base_tokens, Some(10_000));
        assert_eq!(stats.cache_hit_tokens, Some(10_000));
        assert_eq!(stats.cache_missed_tokens, Some(0));
        assert_eq!(stats.cache_miss_count, Some(0));
    }

    /// 写入也算缓存活动（Anthropic 第一次请求只有写没有读）。
    #[test]
    fn write_activity_enables_counting() {
        let mut s = CacheScan::new(None);
        let mut first = req(2_000, 0, 3_000);
        s.observe_stats(&mut first);
        let mut second = req(3_000, 0, 0);
        s.observe_stats(&mut second);
        assert_eq!(second.cache_base_tokens, Some(2_000));
        assert_eq!(second.cache_hit_tokens, Some(0));
        assert_eq!(second.cache_missed_tokens, Some(2_000));
        assert_eq!(second.cache_miss_count, Some(1));
    }

    /// 缺上下文用量的回复不更新基准，也不断链（保留上一条 prev）。
    #[test]
    fn missing_context_keeps_the_chain() {
        let mut s = CacheScan::new(seed(10_000, true));
        let mut unknown = GenStats {
            context_tokens: None,
            cache_read_tokens: Some(5_000),
            ..Default::default()
        };
        s.observe_stats(&mut unknown);
        assert_eq!(s.prev_prompt, Some(10_000));

        let mut next = req(2_000, 0, 0);
        s.observe_stats(&mut next);
        assert_eq!(next.cache_base_tokens, Some(2_000));
        assert_eq!(next.cache_hit_tokens, Some(0));
        assert_eq!(next.cache_missed_tokens, Some(2_000));
        assert_eq!(next.cache_miss_count, Some(1));
    }

    /// 压缩后重置：下一请求只当种子，之后重新建立缓存活动。
    #[test]
    fn reset_starts_a_new_segment() {
        let mut s = CacheScan::new(seed(10_000, true));
        s.reset();
        let mut after = req(2_000, 1_000, 0);
        s.observe_stats(&mut after);
        assert_eq!(after.cache_missed_tokens, None);
        assert_eq!(after.cache_base_tokens, None);
        let mut next = req(3_000, 500, 0);
        s.observe_stats(&mut next);
        assert_eq!(next.cache_base_tokens, Some(2_000));
        assert_eq!(next.cache_hit_tokens, Some(500));
        assert_eq!(next.cache_missed_tokens, Some(1_500));
        assert_eq!(next.cache_miss_count, Some(1));
    }
}
