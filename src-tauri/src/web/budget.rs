//! 一轮联网的搜索/抓取预算。
//!
//! 以前是「搜满 4 次就硬停」。深度AI 那条路不设轮数上限，4 次对正常的查资料
//! 任务太紧；但完全放开又会让模型跑飞、烧掉用户自己的 Key。所以改成两层：
//!
//! - **软提醒**：到 4 次搜索 / 8 次抓取时，在工具结果正文末尾追加一次提醒，
//!   调用照常成功。模型看到提醒就开始收尾，优先用已经查到的资料。
//! - **硬保险丝**：到 12 次搜索 / 24 次抓取时仍然拒绝，给用户留最后一道成本边界。
//!
//! 缓存命中和同一轮已经失败的网址不经过这里（见 `WebRuntime::search` / `fetch`），
//! 所以重复搜同一个词、重试同一个坏网址不会吃掉预算。
//!
//! 提醒只交付一次。跨过软阈值的那次调用如果失败，提醒会顺延到下一次成功的调用。

use crate::error::{fail, Result};

const SEARCH_SOFT: usize = 4;
const SEARCH_HARD: usize = 12;
const FETCH_SOFT: usize = 8;
const FETCH_HARD: usize = 24;

#[derive(Default)]
pub(crate) struct Budget {
    searches: Counter,
    fetches: Counter,
}

impl Budget {
    pub(crate) fn take_search(&mut self) -> Result<()> {
        if !self.searches.take(SEARCH_SOFT, SEARCH_HARD) {
            return fail(format!(
                "这一轮的联网搜索次数到上限了（最多 {SEARCH_HARD} 次）。请根据已经查到的资料回答，不要再搜。"
            ));
        }
        Ok(())
    }

    pub(crate) fn take_fetch(&mut self) -> Result<()> {
        if !self.fetches.take(FETCH_SOFT, FETCH_HARD) {
            return fail(format!(
                "这一轮的网页抓取次数到上限了（最多 {FETCH_HARD} 个）。请根据已经读到的内容回答，不要再抓。"
            ));
        }
        Ok(())
    }

    /// 软提醒。以两个换行开头，调用方直接拼在成功正文末尾即可。
    pub(crate) fn take_search_notice(&mut self) -> Option<String> {
        self.searches.take_notice(|used| {
            format!(
                "\n\n（联网预算提醒：本轮已搜索 {used} 次，预算快用完了。\
                 请开始收尾，优先使用已经查到的资料；到上限后会直接拒绝。）"
            )
        })
    }

    pub(crate) fn take_fetch_notice(&mut self) -> Option<String> {
        self.fetches.take_notice(|used| {
            format!(
                "\n\n（联网预算提醒：本轮已抓取 {used} 个网页，预算快用完了。\
                 请开始收尾，优先使用已经读到的内容；到上限后会直接拒绝。）"
            )
        })
    }
}

#[derive(Default)]
struct Counter {
    used: usize,
    notice_pending: bool,
    notice_taken: bool,
}

impl Counter {
    /// 返回 false = 已经到硬上限，这一次不允许。
    fn take(&mut self, soft: usize, hard: usize) -> bool {
        if self.used >= hard {
            return false;
        }
        self.used += 1;
        if self.used >= soft && !self.notice_taken {
            self.notice_pending = true;
        }
        true
    }

    fn take_notice(&mut self, text: impl FnOnce(usize) -> String) -> Option<String> {
        if !self.notice_pending {
            return None;
        }
        self.notice_pending = false;
        self.notice_taken = true;
        Some(text(self.used))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_notice_fires_once_at_soft_threshold() {
        let mut b = Budget::default();
        for _ in 0..SEARCH_SOFT - 1 {
            b.take_search().unwrap();
            assert!(b.take_search_notice().is_none());
        }
        b.take_search().unwrap();
        let notice = b.take_search_notice().expect("跨过软阈值要有提醒");
        assert!(notice.starts_with("\n\n"));
        assert!(notice.contains(&SEARCH_SOFT.to_string()));
        assert!(b.take_search_notice().is_none(), "提醒只交付一次");

        b.take_search().unwrap();
        assert!(b.take_search_notice().is_none(), "之后不再重复提醒");
    }

    #[test]
    fn search_hard_fuse_still_works() {
        let mut b = Budget::default();
        for _ in 0..SEARCH_HARD {
            b.take_search().expect("硬上限以内都要成功");
        }
        let err = b.take_search().unwrap_err().to_string();
        assert!(err.contains(&SEARCH_HARD.to_string()), "报错要带上硬上限：{err}");
    }

    #[test]
    fn fetch_uses_its_own_counter() {
        let mut b = Budget::default();
        for _ in 0..FETCH_SOFT - 1 {
            b.take_fetch().unwrap();
        }
        assert!(b.take_fetch_notice().is_none());
        b.take_fetch().unwrap();
        assert!(b.take_fetch_notice().is_some());

        // 抓取提醒不影响搜索的计数。
        for _ in 0..SEARCH_SOFT {
            b.take_search().unwrap();
        }
        assert!(b.take_search_notice().is_some());

        for _ in FETCH_SOFT..FETCH_HARD {
            b.take_fetch().unwrap();
        }
        assert!(b.take_fetch().unwrap_err().to_string().contains(&FETCH_HARD.to_string()));
    }

    #[test]
    fn uncounted_calls_do_not_create_a_notice() {
        let mut b = Budget::default();
        // 缓存命中 / 失败网址备忘根本不会调用 take_*，这里模拟「一次都没计数」。
        assert!(b.take_search_notice().is_none());
        assert!(b.take_fetch_notice().is_none());
    }
}
